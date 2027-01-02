import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import {
  createBrowserPaneContent,
  createDagPaneContent,
  createFilePaneContent,
  createRemoteDesktopPaneContent,
  isTerminalTab,
  type TerminalSession,
  type TerminalTab,
  type Worktree,
  type WorkspaceTab,
  type PersistedWorkspaceSession,
} from "../lib/types";
import { createLayoutState, layoutReducer } from "./layout";
import { captureLayoutRecords, withLayoutRecords } from "./layoutMemories";
import {
  applySharedLayout,
  applySharedLayoutToState,
  canonicalJson,
  createLayoutSyncLoop,
  decodeSharedLayout,
  ownerLayoutSessions,
  sharedUrl,
  isValidSharedFileRelPath,
  isValidSharedWorktreeKey,
  mergeLayouts,
  notePublished,
  publishedFor,
  recallPublished,
  settledWithin,
  sharedFileRelPath,
  toRevision,
  toSharedLayout,
  unshownSharedTabs,
  wireWorktreeKey,
  worktreePathDigest,
  withAnswer,
  withMine,
  withShown,
  withUnshownTabs,
  type LayoutSyncLoop,
  type LayoutSyncLoopOptions,
  type LayoutSyncMemory,
  type OwnerSessionList,
  type SharedLayout,
  type SharedLeaf,
  type SharedPane,
  type SharedTab,
} from "./layoutSync";
import { getLiveSessionsForTab } from "./workspaceStore";

function terminalTab(id: string, sessionId: string, label = id): WorkspaceTab {
  return { id, label, sessionId };
}

/** The rebuilt layout's first tab, narrowed so tests can read the terminal-only `sessionId`. */
function firstTerminalTab(layout: ReturnType<typeof createLayoutState>): TerminalTab {
  const tab = layout.tabs[0];
  if (!tab || !isTerminalTab(tab)) throw new Error(`expected a terminal tab, got ${tab?.kind ?? "none"}`);
  return tab;
}

function session(id: string, backendSessionId: string): TerminalSession {
  return {
    id,
    cwd: "/repo",
    workspaceId: "ws",
    worktree: null,
    backendSessionId,
    lifecycle: "working",
    processState: "running",
  };
}

/** A tab with two panes: one leaf per session, split horizontally at 0.4. */
function splitLayout(): ReturnType<typeof createLayoutState> {
  const initial = createLayoutState([terminalTab("tab", "s1")], "tab");
  return layoutReducer(initial, {
    type: "SPLIT_PANE", tabId: "tab", direction: "horizontal", sessionId: "s2", ratio: 0.4,
  });
}

describe("toSharedLayout", () => {
  it("strips every piece of view state and keeps the pane structure", () => {
    const layout = layoutReducer(splitLayout(), { type: "ACTIVATE_TAB", tabId: "tab" });
    const sessions = { s1: session("s1", "backend-1"), s2: session("s2", "backend-2") };
    const shared = toSharedLayout(layout, sessions);

    expect(shared).toEqual([
      {
        id: "tab",
        kind: "terminal",
        label: "tab",
        pinned: false,
        paneTree: expect.objectContaining({
          type: "split",
          direction: "horizontal",
          first: expect.objectContaining({ type: "leaf", backendSessionId: "backend-1" }),
          second: expect.objectContaining({ type: "leaf", backendSessionId: "backend-2" }),
        }),
      },
    ]);
    // No active tab, focus, split mode or leaf view travels with the document.
    const serialized = JSON.stringify(shared);
    for (const forbidden of ["activeTabId", "activeLeafId", "expandedLeafId", "splitMode", "sessionIdsByLeafId", "\"view\""]) {
      expect(serialized).not.toContain(forbidden);
    }
    expect(serialized).toContain("backend-1");
  });

  it("keeps non-terminal tabs as a bare entry with no pane tree", () => {
    const browser: WorkspaceTab = {
      kind: "browser", id: "browser", label: "Docs", browserId: "b1", url: "https://example.com", pinned: true,
    };
    const layout = createLayoutState([terminalTab("tab", "s1"), browser], "tab");
    const shared = toSharedLayout(layout, { s1: session("s1", "backend-1") });
    expect(shared[1]).toEqual({
      id: "browser", kind: "browser", label: "Docs", pinned: true, paneTree: null,
      content: { paneKind: "browser", url: "https://example.com" },
    });
  });

  it("keeps publishing the backend a pane last showed while it has none", () => {
    const exited: TerminalSession = { ...session("s2", "backend-2"), backendSessionId: null, lastBackendSessionId: "backend-2", lifecycle: "exited" };
    const standby: TerminalSession = { ...session("s1", "standby:s1"), lastBackendSessionId: "standby:old" };
    const shared = toSharedLayout(splitLayout(), { s1: standby, s2: exited });
    const tree = shared[0].paneTree;
    if (tree?.type !== "split") throw new Error("expected a split");
    expect(tree.first).toMatchObject({ type: "leaf", backendSessionId: "" });
    expect(tree.second).toMatchObject({ type: "leaf", backendSessionId: "backend-2" });
  });
});

describe("text the owner could not read", () => {
  /** Half of an emoji: Rust refuses the JSON of a document that holds one. */
  const HALF = "\uD83D";
  const isReadable = (value: unknown) => !/\\ud[89a-f]/i.test(JSON.stringify(value));

  it("cuts a long name between two characters", () => {
    const named = (customLabel: string) => toSharedLayout(createLayoutState([{ id: "a", label: "a", sessionId: "s1", customLabel }], "a"), {})[0].customLabel;
    expect(named(`${"a".repeat(199)}\u{1F600} tail`)).toBe("a".repeat(199));
    expect(named(`${"a".repeat(198)}\u{1F600} tail`)).toBe(`${"a".repeat(198)}\u{1F600}`);
    expect(named(`${"b".repeat(250)}`)).toBe("b".repeat(200));
  });

  it("leaves out an agent identity that holds any control character the owner refuses", () => {
    const pane = { ...session("s1", "b"), agentType: "cla\u0085ude", providerSession: { key: "session_id" as const, id: "c\u009f" } };
    const [tab] = toSharedLayout(createLayoutState([{ id: "a", label: "a", sessionId: "s1" }], "a"), { s1: pane });
    expect(tab.paneTree).not.toHaveProperty("agentType");
    expect(tab.paneTree).not.toHaveProperty("providerSession");
  });

  it("replaces half a character in every field of the document", () => {
    const pane = { ...session("s1", `b${HALF}`), agentType: `claude${HALF}`, providerSession: { key: "session_id" as const, id: `c${HALF}` } };
    const layout = createLayoutState([
      { id: `t${HALF}`, label: `title ${HALF}`, sessionId: "s1", customLabel: `${HALF} name` },
      { id: "web", kind: "browser", label: HALF, browserId: "b", url: `https://a.test/${HALF}` },
      { id: "file", kind: "file", label: HALF, customLabel: HALF, path: `/repo/${HALF}.md`, backendSessionId: "", line: null, col: null, workspaceId: null, previewId: "file" },
      { id: "desktop", kind: "remoteDesktop", label: HALF, hostId: `h${HALF}`, sessionId: "" },
    ], "web");
    const tabs = toSharedLayout(layout, { s1: pane }, undefined, "/repo");
    expect(isReadable(HALF)).toBe(false);
    expect(isReadable(tabs)).toBe(true);
    expect(tabs.map((tab) => tab.label)).toEqual(["title \uFFFD", "\uFFFD", "\uFFFD", "\uFFFD"]);
    expect(tabs[2].content).toEqual({ paneKind: "file", fileRelPath: "\uFFFD.md" });
    expect(tabs[0].paneTree).toMatchObject({ backendSessionId: "b\uFFFD", agentType: "claude\uFFFD", providerSession: { id: "c\uFFFD" } });
  });
});

describe("applySharedLayout", () => {
  const doc: SharedLayout = {
    workspaceId: "ws",
    revision: 7,
    tabs: [
      {
        id: "tab",
        kind: "terminal",
        label: "tab",
        pinned: false,
        paneTree: {
          type: "split",
          direction: "horizontal",
          ratio: 0.4,
          first: { type: "leaf", leafId: "leaf-a", backendSessionId: "backend-1" },
          second: { type: "leaf", leafId: "leaf-b", backendSessionId: "backend-2" },
        },
      },
    ],
  };

  it("yields the same tab and pane counts and reuses the live leaf content", () => {
    const before = splitLayout();
    const contentBefore = Object.values(before.layoutsByTabId.tab.contentsByLeafId ?? {});
    const { layout, unattachedBackendSessionIds } = applySharedLayout(before, doc, (backendSessionId) =>
      backendSessionId === "backend-1" ? "s1" : backendSessionId === "backend-2" ? "s2" : null,
    );

    expect(layout.tabs).toHaveLength(before.tabs.length);
    expect(Object.keys(layout.layoutsByTabId)).toHaveLength(Object.keys(before.layoutsByTabId).length);
    const panes = layout.layoutsByTabId.tab;
    expect(Object.values(panes.sessionIdsByLeafId).sort()).toEqual(["s1", "s2"]);
    expect(panes.root).toMatchObject({ type: "split", direction: "horizontal", ratio: 0.4 });
    expect(Object.values(panes.contentsByLeafId ?? {})).toHaveLength(2);
    expect(Object.values(panes.contentsByLeafId ?? {})).toEqual(expect.arrayContaining(contentBefore));
    expect(unattachedBackendSessionIds).toEqual([]);
    expect(layout.activeTabId).toBe("tab");
  });

  it("never mints a shared-session ghost for a leaf that names no backend", () => {
    // A leaf published with an empty backend is the "no PTY" marker: the host wrote it for a
    // pane it could not resolve. Minting a frontend id here names a session that is never
    // created, and because that id is truthy the restore path keeps it instead of falling back
    // to a live session, so the blank pane persists across restarts and republishes as empty.
    const orphaned: SharedLayout = {
      workspaceId: "ws",
      revision: 9,
      tabs: [{
        id: "tab", kind: "terminal", label: "tab", pinned: false,
        paneTree: {
          type: "split", direction: "horizontal", ratio: 0.5,
          first: { type: "leaf", leafId: "leaf-live", backendSessionId: "backend-1" },
          second: { type: "leaf", leafId: "leaf-gone", backendSessionId: "" },
        },
      }],
    };
    const { layout, unattachedBackendSessionIds } = applySharedLayout(
      createLayoutState(), orphaned, (id) => (id === "backend-1" ? "s1" : null),
    );
    const panes = layout.layoutsByTabId.tab;
    expect(panes.sessionIdsByLeafId["leaf-gone"]).toBe("");
    expect(panes.sessionIdsByLeafId["leaf-live"]).toBe("s1");
    expect(Object.values(panes.sessionIdsByLeafId).some((id) => id.startsWith("shared-session:"))).toBe(false);
    expect(unattachedBackendSessionIds).toEqual([]);
  });

  it("keeps a still-spawning split pane bound to its local session when its empty leaf echoes back", () => {
    // A remote split publishes its new leaf before the host PTY exists, so the leaf carries no
    // backend. Applying that document must not strip the pane of the session it is waiting on.
    const local = splitLayout();
    const panes = local.layoutsByTabId.tab;
    const newLeafId = Object.keys(panes.sessionIdsByLeafId).find((leafId) => panes.sessionIdsByLeafId[leafId] === "s2")!;
    const oldLeafId = Object.keys(panes.sessionIdsByLeafId).find((leafId) => leafId !== newLeafId)!;
    const echo: SharedLayout = {
      workspaceId: "ws",
      revision: 3,
      tabs: [{
        id: "tab", kind: "terminal", label: "tab", pinned: false,
        paneTree: {
          type: "split", direction: "horizontal", ratio: 0.4,
          first: { type: "leaf", leafId: oldLeafId, backendSessionId: "backend-1" },
          second: { type: "leaf", leafId: newLeafId, backendSessionId: "" },
        },
      }],
    };
    const { layout } = applySharedLayout(local, echo, (id) => (id === "backend-1" ? "s1" : null));
    const rebuilt = layout.layoutsByTabId.tab;
    expect(rebuilt.sessionIdsByLeafId[newLeafId]).toBe("s2");
    expect(rebuilt.contentsByLeafId?.[newLeafId]).toBe(panes.contentsByLeafId?.[newLeafId]);
    expect(rebuilt.sessionIdsByLeafId[oldLeafId]).toBe("s1");
  });

  it("reports leaves whose backend session has no local proxy yet", () => {
    const { layout, unattachedBackendSessionIds } = applySharedLayout(createLayoutState(), doc, () => null);
    expect(unattachedBackendSessionIds).toEqual(["backend-1", "backend-2"]);
    // An unresolved leaf still renders as a pane keyed by the host identity.
    const panes = layout.layoutsByTabId.tab;
    expect(Object.values(panes.sessionIdsByLeafId)).toEqual(["shared-session:backend-1", "shared-session:backend-2"]);
  });

  it("keeps the local active tab when the document still has it", () => {
    const twoTabs: SharedLayout = {
      ...doc,
      tabs: [{ ...doc.tabs[0], paneTree: { type: "leaf", leafId: "leaf-a", backendSessionId: "backend-1" } },
        { id: "second", kind: "terminal", label: "second", pinned: false,
          paneTree: { type: "leaf", leafId: "leaf-c", backendSessionId: "backend-2" } }],
    };
    const local = createLayoutState([terminalTab("tab", "s1"), terminalTab("second", "s2")], "second");
    const { layout } = applySharedLayout(local, twoTabs, (id) => (id === "backend-1" ? "s1" : "s2"));
    expect(layout.tabs.map((tab) => tab.id)).toEqual(["tab", "second"]);
    expect(layout.activeTabId).toBe("second");
    expect(layout.layoutsByTabId.tab.activeLeafId).toBeDefined();
  });

  it("falls back to the document's first tab when the local active tab is gone", () => {
    const local = createLayoutState([terminalTab("other", "s9"), terminalTab("tab", "s1")], "other");
    const { layout } = applySharedLayout(local, doc, (id) => (id === "backend-1" ? "s1" : null));
    expect(layout.tabs.map((tab) => tab.id)).toEqual(["tab"]);
    expect(layout.activeTabId).toBe("tab");
  });

  it("drops a pane the document no longer contains without touching its session", () => {
    const before = splitLayout();
    const single: SharedLayout = {
      ...doc,
      revision: 8,
      tabs: [{ ...doc.tabs[0], paneTree: { type: "leaf", leafId: "leaf-a", backendSessionId: "backend-1" } }],
    };
    const sessions = { s1: session("s1", "backend-1"), s2: session("s2", "backend-2") };
    const { layout } = applySharedLayout(before, single, (id) => (id === "backend-1" ? "s1" : null));
    expect(Object.values(layout.layoutsByTabId.tab.sessionIdsByLeafId)).toEqual(["s1"]);
    // The detached pane's session survives: detaching a view never closes a host PTY.
    expect(sessions.s2.backendSessionId).toBe("backend-2");
  });

  it("puts a pane that is between backends back on its own leaf instead of minting a ghost", () => {
    const exited: TerminalSession = { ...session("s2", "backend-2"), backendSessionId: null, lastBackendSessionId: "backend-2", lifecycle: "exited" };
    const state = { workspaceId: "ws", layout: splitLayout(), sessions: { s1: session("s1", "backend-1"), s2: exited } };
    const published: SharedLayout = { workspaceId: "ws", revision: 9, tabs: toSharedLayout(state.layout, state.sessions) };
    const { state: next, mintedSessions } = applySharedLayoutToState(state, published);
    expect(mintedSessions).toEqual([]);
    expect(Object.values(next.layout.layoutsByTabId.tab.sessionIdsByLeafId).sort()).toEqual(["s1", "s2"]);
  });
});

describe("decoding", () => {
  it("accepts revisions as numbers or decimal strings", () => {
    expect(toRevision(7)).toBe(7);
    expect(toRevision("7")).toBe(7);
    expect(toRevision(0)).toBe(0);
    expect(toRevision(-1)).toBeNull();
    expect(toRevision("07")).toBeNull();
    expect(toRevision(1.5)).toBeNull();
  });

  it("rejects documents it cannot rebuild", () => {
    expect(() => decodeSharedLayout({ workspaceId: "ws", revision: 1, tabs: [{ id: "t", label: "t", pinned: false, kind: "terminal", paneTree: { type: "leaf", leafId: "l" } }] }))
      .toThrow(/INVALID_SHARED_LAYOUT:pane.backendSessionId/);
    expect(() => decodeSharedLayout({ workspaceId: "ws", revision: "x", tabs: [] })).toThrow(/revision/);
  });
});

function deferred<T>() {
  let resolve!: (value: T) => void;
  const promise = new Promise<T>((settle) => { resolve = settle; });
  return { promise, resolve };
}

const emptyDoc = (revision: number): SharedLayout => ({ workspaceId: "ws", revision, tabs: [] });

describe("createLayoutSyncLoop", () => {
  it("answers a regressed revision (fresh daemon) by republishing on the host", async () => {
    const puts: number[] = [];
    const docs = [emptyDoc(4), emptyDoc(0)];
    let gets = 0;
    const loop = createLayoutSyncLoop({
      isPaired: false,
      transport: {
        get: async () => {
          const doc = docs[Math.min(gets, docs.length - 1)];
          gets += 1;
          if (gets > 2) loop.stop();
          return doc;
        },
        put: async (baseRevision, tabs) => {
          puts.push(baseRevision);
          return { layout: { ...emptyDoc(baseRevision + 1), tabs }, conflict: false };
        },
      },
      readLocal: () => [{ id: "tab", kind: "terminal", label: "tab", pinned: false, paneTree: null }],
      applyRemote: () => {},
    });
    await loop.start();
    // The second read hands back revision 0: the host rewrites its document from base 0.
    expect(puts).toContain(0);
  });

  it("publishes a local change with the base revision it last saw", async () => {
    vi.useFakeTimers();
    try {
      const puts: Array<{ baseRevision: number; tabs: SharedTab[] }> = [];
      const applied: SharedLayout[] = [];
      const loop = createLayoutSyncLoop({
        isPaired: true,
        transport: {
          get: async () => emptyDoc(5),
          put: async (baseRevision, tabs) => {
            puts.push({ baseRevision, tabs });
            return { layout: { ...emptyDoc(baseRevision + 1), tabs }, conflict: false };
          },
        },
        readLocal: () => [{ id: "tab", kind: "terminal", label: "tab", pinned: false, paneTree: null }],
        applyRemote: (doc) => applied.push(doc),
      });

      const started = loop.start();
      await vi.advanceTimersByTimeAsync(0);
      loop.localChanged();
      await vi.advanceTimersByTimeAsync(300);
      await loop.flush();
      expect(puts).toEqual([{ baseRevision: 5, tabs: [expect.objectContaining({ id: "tab" })] }]);
      expect(loop.revision()).toBe(6);
      // Only the document read at start was applied; the loop's own publish never echoes back.
      expect(applied).toEqual([emptyDoc(5)]);
      loop.stop();
      await started;
    } finally {
      vi.useRealTimers();
    }
  });

  it.each([["its put", false], ["its read", true]])("keeps an edit that was never sent when %s finds the document lost and another window begins it first", async (_how, isRead) => {
    vi.useFakeTimers();
    try {
      const tab = (label: string): SharedTab => ({ id: "a", kind: "browser", label, pinned: false, paneTree: null, content: { paneKind: "browser", url: "https://a.test/" } });
      let layout = [tab("old")];
      let stored: SharedLayout = { ...emptyDoc(3), startId: "first", tabs: layout };
      const bases: number[] = [];
      const begunMeanwhile: SharedLayout = { ...emptyDoc(1), startId: "second", tabs: [tab("old")] };
      let answerRead = (_doc: SharedLayout) => {};
      const loop = createLayoutSyncLoop({
        isPaired: false,
        transport: {
          get: (after) => (after === null ? Promise.resolve(stored) : new Promise((resolve) => { answerRead = resolve; })),
          put: async (base, tabs) => {
            bases.push(base);
            if (base === 0) stored = begunMeanwhile;
            if (base !== stored.revision) return { layout: stored, conflict: true };
            stored = { ...stored, revision: base + 1, tabs };
            return { layout: stored, conflict: false };
          },
        },
        readLocal: () => layout,
        applyRemote: (doc) => { layout = doc.tabs; },
      });
      void loop.start();
      await vi.advanceTimersByTimeAsync(0);
      stored = emptyDoc(0);
      layout = [tab("mine")];
      loop.localChanged();
      if (isRead) answerRead(stored);
      await vi.advanceTimersByTimeAsync(5_000);
      // The read came first only if nothing was ever sent onto the lost document.
      expect(bases).toEqual(isRead ? [0, 1] : [3, 0, 1]);
      expect(stored).toMatchObject({ startId: "second", tabs: [{ label: "mine" }] });
      expect(layout).toMatchObject([{ label: "mine" }]);
      loop.stop();
    } finally {
      vi.useRealTimers();
    }
  });

  it("sends an edit again once the document's owner is reachable", async () => {
    vi.useFakeTimers();
    try {
      const puts: number[] = [];
      let reachable = false;
      const loop = createLayoutSyncLoop({
        isPaired: true,
        transport: {
          get: async () => emptyDoc(5),
          put: async (baseRevision, tabs) => {
            puts.push(baseRevision);
            if (!reachable) throw { code: "MACHINE_SERVICE_UNAVAILABLE" };
            return { layout: { ...emptyDoc(baseRevision + 1), tabs }, conflict: false };
          },
        },
        readLocal: () => [{ id: "tab", kind: "terminal", label: "tab", pinned: false, paneTree: null }],
        applyRemote: () => {},
      });

      const started = loop.start();
      await vi.advanceTimersByTimeAsync(0);
      loop.localChanged();
      await vi.advanceTimersByTimeAsync(300);
      reachable = true;
      await vi.advanceTimersByTimeAsync(1_000);
      expect(puts).toEqual([5, 5]);
      expect(loop.revision()).toBe(6);
      loop.stop();
      await started;
    } finally {
      vi.useRealTimers();
    }
  });

  it("applies a renamed leaf that arrives without a new revision", async () => {
    vi.useFakeTimers();
    try {
      const applied: SharedLayout[] = [];
      const named = (id: string): SharedLayout => ({
        ...emptyDoc(5),
        tabs: [{
          id: "tab", kind: "terminal", label: "tab", pinned: false,
          paneTree: { type: "leaf", leafId: "leaf", backendSessionId: id },
        }],
      });
      const answers = [named("waiting"), named("started")];
      const loop = createLayoutSyncLoop({
        isPaired: true,
        transport: {
          get: async () => answers.shift() ?? named("started"),
          put: async (baseRevision, tabs) => ({ layout: { ...emptyDoc(baseRevision + 1), tabs }, conflict: false }),
        },
        readLocal: () => [],
        applyRemote: (doc) => applied.push(doc),
      });

      const started = loop.start();
      await vi.advanceTimersByTimeAsync(1_000);
      expect(applied).toEqual([named("waiting"), named("started")]);
      loop.stop();
      await started;
    } finally {
      vi.useRealTimers();
    }
  });

  it("applies the returned document when the host reports a conflict", async () => {
    vi.useFakeTimers();
    try {
      const applied: SharedLayout[] = [];
      const remote: SharedLayout = {
        workspaceId: "ws",
        revision: 9,
        tabs: [{ id: "remote", kind: "terminal", label: "remote", pinned: false, paneTree: null }],
      };
      const loop = createLayoutSyncLoop({
        isPaired: true,
        transport: {
          get: async () => emptyDoc(9),
          put: async () => ({ layout: remote, conflict: true }),
        },
        // A local layout that differs from the stored document, so the publish is a real change.
        readLocal: () => [{ id: "local", kind: "terminal", label: "local", pinned: false, paneTree: null }],
        applyRemote: (doc) => applied.push(doc),
      });

      const started = loop.start();
      await vi.advanceTimersByTimeAsync(0);
      loop.localChanged();
      await loop.flush();
      // The initial poll applies revision 9; the conflicting put then applies the host's copy
      // with the tab this window added kept beside it.
      expect(applied[0]).toEqual(emptyDoc(9));
      expect(applied[1].tabs.map((tab) => tab.id)).toEqual(["remote", "local"]);
      expect(loop.revision()).toBe(9);
      loop.stop();
      await started;
    } finally {
      vi.useRealTimers();
    }
  });

  it("never publishes a paired client over revision 0 of an owner that cannot take it", async () => {
    vi.useFakeTimers();
    try {
      const put = vi.fn(async () => ({ layout: emptyDoc(1), conflict: false }));
      const loop = createLayoutSyncLoop({
        isPaired: true,
        transport: { get: async () => emptyDoc(0), put },
        readLocal: () => [],
        applyRemote: () => {},
      });
      const started = loop.start();
      await vi.advanceTimersByTimeAsync(0);
      loop.localChanged();
      await loop.flush();
      expect(put).not.toHaveBeenCalled();
      loop.stop();
      await started;
    } finally {
      vi.useRealTimers();
    }
  });

  it("publishes first when the host owns revision 0 and does not reapply its own document", async () => {
    vi.useFakeTimers();
    try {
      const applied: SharedLayout[] = [];
      // A stateful host: reads return whatever the last publish stored, as the daemon does.
      let stored = emptyDoc(0);
      const put = vi.fn(async () => {
        stored = emptyDoc(1);
        return { layout: stored, conflict: false };
      });
      const loop = createLayoutSyncLoop({
        isPaired: false,
        transport: {
          get: async (after) => {
            // A long poll on the current revision parks; stop the loop instead of spinning.
            if (after !== null && after === stored.revision) {
              loop.stop();
              return null;
            }
            return stored;
          },
          put,
        },
        readLocal: () => [],
        applyRemote: (doc) => applied.push(doc),
      });
      const started = loop.start();
      await vi.advanceTimersByTimeAsync(0);
      expect(put).toHaveBeenCalledTimes(1);
      expect(applied).toEqual([]);
      expect(loop.revision()).toBe(1);
      loop.stop();
      await started;
    } finally {
      vi.useRealTimers();
    }
  });

  it("applies a remote document newer than the last revision it saw", async () => {
    vi.useFakeTimers();
    try {
      const applied: SharedLayout[] = [];
      const second = deferred<SharedLayout>();
      const polls: Array<number | null> = [];
      const loop = createLayoutSyncLoop({
        isPaired: true,
        transport: {
          get: async (after) => {
            polls.push(after);
            if (polls.length === 1) return emptyDoc(3);
            // The second poll is the long poll: it stays open until the host has a document.
            return second.promise;
          },
          put: async () => ({ layout: emptyDoc(5), conflict: false }),
        },
        readLocal: () => [],
        applyRemote: (doc) => applied.push(doc),
      });
      const started = loop.start();
      await vi.advanceTimersByTimeAsync(0);
      const remote: SharedLayout = {
        workspaceId: "ws", revision: 4,
        tabs: [{ id: "x", kind: "terminal", label: "x", pinned: false, paneTree: null }],
      };
      second.resolve(remote);
      await vi.advanceTimersByTimeAsync(0);
      // The first poll has no revision yet; every later one resumes from what it applied.
      expect(polls.slice(0, 3)).toEqual([null, 3, 4]);
      expect(applied).toEqual([emptyDoc(3), remote]);
      expect(loop.revision()).toBe(4);
      loop.stop();
      await started;
    } finally {
      vi.useRealTimers();
    }
  });
});


function worktree(path: string, identity?: { wsId: string; slug: string } | null): Worktree {
  return {
    ...(identity === undefined ? {} : { identity }),
    path,
    head: "abc123",
    branch: null,
    bare: false,
    detached: false,
    locked: null,
    prunable: null,
  };
}

describe("wireWorktreeKey", () => {
  // Also in the table of `a_worktree_has_the_key_the_clients_use` in `worktree_naming.rs`.
  it.each([
    ["/repo/wt/feat", "ext:a02f472d64efd099"],
    ["C:\\Repo\\wt\\Feat", "ext:7b5d2652bc11432e"],
    ["\\\\?\\c:\\repo\\wt\\feat\\", "ext:7b5d2652bc11432e"],
    ["\\\\?\\UNC\\Host\\share\\Feat", "ext:6502db4a08d97a26"],
  ])("digests an external worktree path %s", (path, key) => {
    expect(wireWorktreeKey(worktree(path), null, "ws")).toBe(key);
  });

  it("derives the same bucket for the desktop and a paired client of one managed worktree", () => {
    // The paired client sees the host's worktree through its identity, never through a path.
    const desktop = worktree("/Users/alice/repo/.ferryx-worktrees/ws/feat-1", { wsId: "ws", slug: "feat-1" });
    const paired = worktree("C:\\Users\\alice\\repo\\.ferryx-worktrees\\ws\\feat-1", { wsId: "ws", slug: "feat-1" });
    expect(wireWorktreeKey(desktop, "/Users/alice/repo", "ws")).toBe("wt:feat-1");
    expect(wireWorktreeKey(paired, "/Users/alice/repo", "ws")).toBe("wt:feat-1");
  });

  // The table of `a_worktree_has_the_key_the_clients_use` in `worktree_naming.rs`.
  it.each([
    ["ws", "/repo/.ferryx-worktrees/ws/feat-1", "wt:feat-1"],
    ["ws", "C:\\repo\\.ferryx-worktrees\\ws\\feat-1\\", "wt:feat-1"],
    ["ws", "/repo/.orca-worktrees/ws/old", "wt:old"],
    ["ssh:0123456789abcdef", "/repo/.ferryx-worktrees/ssh-0123456789ab/feat", "wt:feat"],
    ["ws", "/repo/.ferryx-worktrees/old/feat-1", null],
    ["ws", "/repo/.orca-worktrees/wt-old", null],
    ["ws", "/repo/.ferryx-worktrees/ssh-0123456789ab/feat", null],
    ["ws", "/repo/.ferryx-worktrees/ws/fix/login", null],
    ["ws", "/repo/.ferryx-worktrees/ws/\ub85c\uadf8\uc778", null],
    ["ws", "/repo/.ferryx-worktrees/ws/a..b", null],
    ["ws", "/repo/.ferryx-worktrees/ws", null],
    ["ws", "/repo/side/", "ext:268c576ca5482ab0"],
    ["ws", "/repo/\uac00", "ext:d46c87959b02b7b1"],
    ["ws", "\\\\?\\C:\\Repo\\Side", "ext:b2114a05b67cbde9"],
  ])("names for the project %s the worktree %s", (workspaceId, path, named) => {
    const key = named ?? `ext:${worktreePathDigest(path)}`;
    expect(isValidSharedWorktreeKey(key)).toBe(true);
    expect(wireWorktreeKey({ path }, "/repo", workspaceId)).toBe(key);
    expect(wireWorktreeKey({ path, identity: null }, "/repo", workspaceId)).toBe(key);
    // Registered as a project of its own, it is that project's main checkout.
    expect(wireWorktreeKey({ path }, path, workspaceId)).toBe("main");
  });

  it("names the main checkout `main` and never a path", () => {
    expect(wireWorktreeKey(worktree("/Users/alice/repo"), "/Users/alice/repo/", "ws")).toBe("main");
    expect(wireWorktreeKey(worktree("."), "/Users/alice/repo", "ws")).toBe("main");
  });

  it("digests an unmanaged external worktree into 16 hex characters", () => {
    const external = wireWorktreeKey(worktree("/Volumes/scratch/feature-b"), "/Users/alice/repo", "ws");
    expect(external).toMatch(/^ext:[0-9a-f]{16}$/);
    // Deterministic and path-free: the same checkout always lands in the same bucket.
    expect(wireWorktreeKey(worktree("/Volumes/scratch/feature-b"), "/Users/alice/repo", "ws")).toBe(external);
    expect(external).not.toContain("scratch");
    expect(external).not.toContain("feature-b");
    expect(isValidSharedWorktreeKey(external ?? "")).toBe(true);
    // A different checkout cannot collide by accident with a managed slug.
    expect(wireWorktreeKey(worktree("/Volumes/scratch/feature-c"), "/Users/alice/repo", "ws")).not.toBe(external);
  });

  it("refuses a slug the host would reject instead of leaking its path", () => {
    const unsafe = worktree("/Users/alice/repo/.ferryx-worktrees/ws/../escape", { wsId: "ws", slug: "../escape" });
    const key = wireWorktreeKey(unsafe, "/Users/alice/repo", "ws");
    expect(key).toMatch(/^ext:[0-9a-f]{16}$/);
    expect(isValidSharedWorktreeKey(key ?? "")).toBe(true);
  });

  it("accepts exactly the three key forms the host validates", () => {
    for (const key of ["main", "wt:feat-1", "wt:a.b_c-d", "ext:0123456789abcdef"]) {
      expect(isValidSharedWorktreeKey(key)).toBe(true);
    }
    for (const key of ["", "/Users/alice/repo", "C:\\repo", "wt:", "wt:../x", "wt:a/b", "ext:XYZ", "ext:123", "feat-1"]) {
      expect(isValidSharedWorktreeKey(key)).toBe(false);
    }
  });
});

describe("sharedFileRelPath", () => {
  it("makes a workspace file relative and drops anything outside it", () => {
    expect(sharedFileRelPath("/Users/alice/repo/src/a.ts", "/Users/alice/repo")).toBe("src/a.ts");
    expect(sharedFileRelPath("src/a.ts", "/Users/alice/repo")).toBe("src/a.ts");
    expect(sharedFileRelPath("C:\\repo\\src\\a.ts", "C:\\repo")).toBe("src/a.ts");
    // Outside the workspace, or no root to make it relative to: nothing is published.
    expect(sharedFileRelPath("/etc/passwd", "/Users/alice/repo")).toBeUndefined();
    expect(sharedFileRelPath("/Users/alice/repo/src/a.ts")).toBeUndefined();
    expect(sharedFileRelPath("/Users/alice/repo/../secret", "/Users/alice/repo")).toBeUndefined();
  });

  it("matches the host's relative-path contract", () => {
    expect(isValidSharedFileRelPath("src/a.ts")).toBe(true);
    for (const path of ["", "/src/a.ts", "src\\a.ts", "../a.ts", "src/../a.ts", "C:/a.ts", "a".repeat(513)]) {
      expect(isValidSharedFileRelPath(path)).toBe(false);
    }
  });
});

describe("non-terminal pane leaves", () => {
  function mixedLayout(): ReturnType<typeof createLayoutState> {
    const initial = createLayoutState([terminalTab("tab", "s1")], "tab");
    return layoutReducer(initial, {
      type: "SPLIT_PANE",
      tabId: "tab",
      direction: "horizontal",
      newLeafId: "leaf-browser",
      ratio: 0.5,
      content: createBrowserPaneContent({ browserId: "b1", url: "https://example.com" }),
    });
  }

  it("publishes the non-terminal leaf with its kind and metadata", () => {
    const shared = toSharedLayout(mixedLayout(), { s1: session("s1", "backend-1") }, undefined, "/Users/alice/repo");
    const paneTree = shared[0].paneTree;
    expect(paneTree).toMatchObject({
      type: "split",
      first: { type: "leaf", leafId: "leaf-init", backendSessionId: "backend-1" },
      second: {
        type: "leaf",
        leafId: "leaf-browser",
        backendSessionId: "",
        paneKind: "browser",
        browserId: "b1",
        url: "https://example.com",
      },
    });
  });

  it("publishes a workspace-relative file path and never an absolute one", () => {
    const fileContent = createFilePaneContent({
      path: "/Users/alice/repo/src/a.ts",
      backendSessionId: "",
      line: 3,
      col: null,
      workspaceId: "ws",
      previewId: "p1",
    });
    const layout = layoutReducer(createLayoutState([terminalTab("tab", "s1")], "tab"), {
      type: "SPLIT_PANE", tabId: "tab", direction: "vertical", newLeafId: "leaf-file", content: fileContent,
    });
    const shared = toSharedLayout(layout, { s1: session("s1", "backend-1") }, undefined, "/Users/alice/repo");
    const serialized = JSON.stringify(shared);
    expect(serialized).toContain('"fileRelPath":"src/a.ts"');
    expect(serialized).not.toContain("/Users/alice");

    const outside = toSharedLayout(
      layoutReducer(createLayoutState([terminalTab("tab2", "s2")], "tab2"), {
        type: "SPLIT_PANE", tabId: "tab2", direction: "vertical", newLeafId: "leaf-out",
        content: createFilePaneContent({
          path: "/etc/passwd", backendSessionId: "", line: null, col: null, workspaceId: null, previewId: "p2",
        }),
      }),
      {},
      undefined,
      "/Users/alice/repo",
    );
    expect(JSON.stringify(outside)).not.toContain("fileRelPath");
    expect(JSON.stringify(outside)).not.toContain("/etc/passwd");
  });

  it("round-trips a mixed split without minting a shared-session ghost terminal", () => {
    const before = mixedLayout();
    const shared = toSharedLayout(before, { s1: session("s1", "backend-1") }, undefined, "/Users/alice/repo");
    const doc: SharedLayout = { workspaceId: "ws", worktreeKey: "wt:feat-1", revision: 2, tabs: shared };
    const decoded = decodeSharedLayout(JSON.parse(JSON.stringify(doc)));
    expect(decoded.worktreeKey).toBe("wt:feat-1");

    const { layout } = applySharedLayout(createLayoutState(), decoded, (id) => (id === "backend-1" ? "s1" : null));
    const panes = layout.layoutsByTabId.tab;
    expect(Object.values(panes.sessionIdsByLeafId).filter(Boolean)).toEqual(["s1"]);
    expect(panes.sessionIdsByLeafId["leaf-browser"]).toBe("");
    expect(panes.contentsByLeafId?.["leaf-browser"]).toMatchObject({ kind: "browser", browser: { browserId: "b1" } });
    expect(Object.values(panes.sessionIdsByLeafId).some((id) => id.startsWith("shared-session:"))).toBe(false);
    expect(firstTerminalTab(layout).sessionId).toBe("s1");
  });

  it("reads that a pin was taken off, and only from a tab without one", () => {
    const tabs = [true, false].map((pinned) => ({ id: `pinned-${pinned}`, kind: "browser", label: "t", pinned, unpinned: true, paneTree: null, content: { paneKind: "browser", url: "https://a.test/" } }));
    const decoded = decodeSharedLayout({ workspaceId: "ws", revision: 1, tabs });
    expect(decoded.tabs.map((tab) => tab.unpinned)).toEqual([undefined, true]);
  });

  it("restores dag and remoteDesktop leaves and drops retired changes leaves and tabs", () => {
    // A document an older window published may still name the retired Changes pane.
    const doc = decodeSharedLayout({
      workspaceId: "ws",
      revision: 1,
      tabs: [
        {
          id: "tab", kind: "terminal", label: "tab", pinned: false,
          paneTree: {
            type: "split", direction: "horizontal", ratio: 0.5,
            first: { type: "leaf", leafId: "l-changes", backendSessionId: "", paneKind: "changes" },
            second: {
              type: "split", direction: "vertical", ratio: 0.5,
              first: { type: "leaf", leafId: "l-dag", backendSessionId: "", paneKind: "dag", dagRunId: "run-1" },
              second: { type: "leaf", leafId: "l-rd", backendSessionId: "", paneKind: "remoteDesktop", hostId: "host-1" },
            },
          },
        },
        { id: "changes-tab", kind: "changes", label: "Changes", pinned: false, paneTree: null },
        {
          id: "only-changes", kind: "terminal", label: "only", pinned: false,
          paneTree: { type: "leaf", leafId: "l-only", backendSessionId: "", paneKind: "changes" },
        },
      ],
    });
    expect(doc.tabs.map((tab) => tab.id)).toEqual(["tab"]);
    expect(doc.tabs[0].paneTree).toMatchObject({ type: "split", direction: "vertical" });
    const { layout } = applySharedLayout(createLayoutState(), doc, () => null);
    const contents = layout.layoutsByTabId.tab.contentsByLeafId ?? {};
    expect(contents["l-changes"]).toBeUndefined();
    expect(contents["l-dag"]).toMatchObject({ kind: "dag", dag: { runId: "run-1" } });
    expect(contents["l-rd"]).toEqual(createRemoteDesktopPaneContent("host-1"));
    expect(Object.values(layout.layoutsByTabId.tab.sessionIdsByLeafId)).toEqual(["", ""]);
    expect(JSON.stringify(toSharedLayout(layout, {}))).not.toContain('"changes"');
  });

  it("keeps a browser tab as a bare entry with no pane tree", () => {
    const browser: WorkspaceTab = {
      kind: "browser", id: "browser", label: "Docs", browserId: "b1", url: "https://example.com", pinned: true,
    };
    const layout = layoutReducer(createLayoutState([browser], "browser"), {
      type: "SPLIT_PANE", tabId: "browser", direction: "horizontal", newLeafId: "leaf-extra",
      content: createDagPaneContent({ runId: null }),
    });
    // A non-terminal tab publishes its own content and never a pane tree.
    expect(toSharedLayout(layout, {}, undefined, "/repo")).toEqual([
      {
        id: "browser", kind: "browser", label: "Docs", pinned: true, paneTree: null,
        content: { paneKind: "browser", url: "https://example.com" },
      },
    ]);
  });
});

describe("rebuildTab session identity", () => {
  it("gives a newly received remote terminal tab its live session id", () => {
    const doc: SharedLayout = {
      workspaceId: "ws",
      revision: 4,
      tabs: [{
        id: "remote-tab", kind: "terminal", label: "remote", pinned: false,
        paneTree: {
          type: "split", direction: "horizontal", ratio: 0.5,
          first: { type: "leaf", leafId: "l1", backendSessionId: "backend-1" },
          second: { type: "leaf", leafId: "l2", backendSessionId: "", paneKind: "browser", browserId: "b1", url: "https://x.test" },
        },
      }],
    };
    const { layout } = applySharedLayout(createLayoutState(), doc, (id) => (id === "backend-1" ? "s1" : null));
    const tab = layout.tabs[0];
    expect(tab).toMatchObject({ id: "remote-tab", kind: "terminal", sessionId: "s1" });
    expect(layout.layoutsByTabId["remote-tab"].activeLeafId).toBe("l1");
    expect(layout.layoutsByTabId["remote-tab"].sessionIdsByLeafId["l1"]).toBe("s1");
  });

  it("prefers the active leaf's session when a split tab has several terminals", () => {
    const doc: SharedLayout = {
      workspaceId: "ws",
      revision: 1,
      tabs: [{
        id: "t", kind: "terminal", label: "t", pinned: false,
        paneTree: {
          type: "split", direction: "horizontal", ratio: 0.5,
          first: { type: "leaf", leafId: "l1", backendSessionId: "backend-1" },
          second: { type: "leaf", leafId: "l2", backendSessionId: "backend-2" },
        },
      }],
    };
    const { layout } = applySharedLayout(createLayoutState(), doc, (id) => `front-${id}`);
    expect(layout.layoutsByTabId.t.sessionIdsByLeafId.l1).toBe("front-backend-1");
    expect(firstTerminalTab(layout).sessionId).toBe("front-backend-1");
  });

  const leaf = (leafId: string, backendSessionId: string): SharedPane => ({ type: "leaf", leafId, backendSessionId });
  const split = (first: SharedPane, second: SharedPane): SharedPane => (
    { type: "split", direction: "horizontal", ratio: 0.5, first, second });
  const dag: SharedPane = { type: "leaf", leafId: "b", backendSessionId: "", paneKind: "dag", dagRunId: "run-1" };
  const shared = (id: string, paneTree: SharedPane): SharedTab => ({ id, kind: "terminal", label: id, pinned: false, paneTree });
  /** One tab that names the session of its second pane, which is not the active one. */
  const kept = () => {
    const layout = createLayoutState([terminalTab("tab", "s2")], "tab");
    layout.layoutsByTabId.tab = {
      root: {
        type: "split", direction: "horizontal", ratio: 0.5,
        first: { type: "leaf", leafId: "a" }, second: { type: "leaf", leafId: "b" },
      },
      activeLeafId: "a", expandedLeafId: null, sessionIdsByLeafId: { a: "s1", b: "s2" },
    };
    const sessions = { s1: session("s1", "backend-1"), s2: session("s2", "backend-2") };
    return { workspaceId: "ws", worktrees: [], activeWorktreePath: "/repo", layout, sessions };
  };

  it.each([
    ["its own session while a pane shows it", split(leaf("a", "backend-new"), leaf("b", "backend-2")), "s2"],
    ["the session that replaced its own", split(leaf("a", "backend-1"), leaf("b", "backend-new")), "layout-sync:backend-new"],
    ["the first pane's session once its own pane is gone", split(leaf("c", "backend-new"), leaf("a", "backend-1")), "layout-sync:backend-new"],
    ["no session once no pane shows one", dag, ""],
  ])("keeps a tab naming %s", (_name, paneTree, expected) => {
    const { state } = applySharedLayoutToState(kept(), { workspaceId: "ws", revision: 2, tabs: [shared("tab", paneTree)] });
    expect(firstTerminalTab(state.layout).sessionId).toBe(expected);
  });

  it("does not close a live session with the tab it was moved out of", () => {
    const { state } = applySharedLayoutToState(kept(), {
      workspaceId: "ws", revision: 2,
      tabs: [shared("tab", leaf("a", "backend-1")), shared("other", leaf("b", "backend-2"))],
    });
    expect(getLiveSessionsForTab(state, "tab").map(({ id }) => id)).toEqual(["s1"]);
    expect(getLiveSessionsForTab(state, "other").map(({ id }) => id)).toEqual(["s2"]);
  });
});

describe("a put answered with other leaf sessions", () => {
  const tab = (backendSessionId: string): SharedTab => ({
    id: "tab", kind: "terminal", label: "tab", pinned: false,
    paneTree: { type: "leaf", leafId: "leaf", backendSessionId },
  });

  it("applies the renamed leaf once and puts nothing back", async () => {
    let local = [tab("ssh-pending:1")];
    const put = vi.fn(async (baseRevision: number) => ({
      layout: { workspaceId: "ws", revision: baseRevision + 1, tabs: [tab("backend-1")] },
      conflict: false,
    }));
    const applyRemote = vi.fn((doc: SharedLayout) => { local = doc.tabs; });
    const loop = createLayoutSyncLoop({
      transport: { get: async () => null, put },
      isPaired: false,
      readLocal: () => local,
      applyRemote,
    });

    loop.localChanged();
    await loop.flush();
    loop.localChanged();
    await loop.flush();
    loop.stop();

    expect(applyRemote).toHaveBeenCalledTimes(1);
    expect(local).toEqual([tab("backend-1")]);
    expect(put).toHaveBeenCalledTimes(1);
  });
});

describe("edits during an in-flight put", () => {
  it("sends the second edit after the held put settles and never applies over it", async () => {
    const tab = (label: string): SharedTab => ({ id: "t", kind: "terminal", label, pinned: false, paneTree: null });
    let local = [tab("first")];
    const held = deferred<{ layout: SharedLayout; conflict: boolean }>();
    const put = vi.fn(async (base: number, tabs: SharedTab[]) => (
      put.mock.calls.length === 1 ? held.promise : { layout: { ...emptyDoc(base + 1), tabs }, conflict: false }
    ));
    const applyRemote = vi.fn();
    const loop = createLayoutSyncLoop({
      isPaired: false, transport: { get: async () => null, put }, readLocal: () => local, applyRemote,
    });
    loop.localChanged();
    const first = loop.flush();
    local = [tab("second")];
    loop.localChanged();
    const second = loop.flush();
    held.resolve({ layout: { ...emptyDoc(1), tabs: [tab("first")] }, conflict: false });
    await Promise.all([first, second]);
    loop.stop();

    expect(put.mock.calls.map((call) => call[1])).toEqual([[tab("first")], [tab("second")]]);
    expect(applyRemote).not.toHaveBeenCalled();
  });
});

describe("a poll that delivers this window's own put first", () => {
  it("does not apply it over an edit made after the put was sent", async () => {
    const tab = (label: string): SharedTab => ({ id: "t", kind: "terminal", label, pinned: false, paneTree: null });
    let local = [tab("first")];
    const sent = deferred<void>();
    const held = deferred<{ layout: SharedLayout; conflict: boolean }>();
    const own = deferred<SharedLayout>();
    const secondRead = deferred<void>();
    const applyRemote = vi.fn();
    const put = vi.fn(async (base: number, tabs: SharedTab[]) => {
      if (put.mock.calls.length > 1) return { layout: { ...emptyDoc(base + 1), tabs }, conflict: false };
      sent.resolve();
      return held.promise;
    });
    let reads = 0;
    const loop = createLayoutSyncLoop({
      isPaired: false,
      transport: {
        get: async () => {
          reads += 1;
          if (reads === 1) return { ...emptyDoc(3), tabs: local };
          if (reads === 2) {
            secondRead.resolve();
            return own.promise;
          }
          return new Promise<SharedLayout>(() => {});
        },
        put,
      },
      readLocal: () => local,
      applyRemote,
    });
    void loop.start();
    await secondRead.promise;
    applyRemote.mockClear();
    local = [tab("second")];
    loop.localChanged();
    const flushed = loop.flush();
    await sent.promise;
    own.resolve({ ...emptyDoc(4), tabs: [tab("second")] });
    await Promise.resolve();
    local = [tab("third")];
    loop.localChanged();
    held.resolve({ layout: { ...emptyDoc(4), tabs: [tab("second")] }, conflict: false });
    await flushed;
    await loop.flush();
    loop.stop();

    expect(applyRemote).not.toHaveBeenCalled();
    expect(put.mock.calls.at(-1)?.[1]).toEqual([tab("third")]);
  });
});

describe("a put the owner saved but whose answer was lost", () => {
  it("is not applied over an edit made during the wait", async () => {
    const tab = (label: string): SharedTab => ({ id: "t", kind: "terminal", label, pinned: false, paneTree: null });
    let local = [tab("first")];
    let dropAnswer!: (error: Error) => void;
    const lost = new Promise<never>((_resolve, reject) => { dropAnswer = reject; });
    const own = deferred<SharedLayout>();
    const secondRead = deferred<void>();
    const resent = deferred<void>();
    const applyRemote = vi.fn();
    const put = vi.fn(async (base: number, tabs: SharedTab[]) => {
      if (put.mock.calls.length === 1) return lost;
      if (base === 3) return { layout: { ...emptyDoc(4), tabs: [tab("second")] }, conflict: true };
      resent.resolve();
      return { layout: { ...emptyDoc(base + 1), tabs }, conflict: false };
    });
    let reads = 0;
    const loop = createLayoutSyncLoop({
      isPaired: false,
      transport: {
        get: async () => {
          reads += 1;
          if (reads === 1) return { ...emptyDoc(3), tabs: [tab("first")] };
          if (reads > 2) return new Promise<SharedLayout>(() => {});
          secondRead.resolve();
          return own.promise;
        },
        put,
      },
      readLocal: () => local,
      applyRemote,
    });
    void loop.start();
    await secondRead.promise;
    applyRemote.mockClear();
    local = [tab("second")];
    loop.localChanged();
    const flushed = loop.flush().catch(() => {});
    local = [tab("third")];
    loop.localChanged();
    dropAnswer(new Error("connection lost"));
    own.resolve({ ...emptyDoc(4), tabs: [tab("second")] });
    await flushed;
    await resent.promise;
    loop.stop();

    expect(applyRemote).not.toHaveBeenCalled();
    expect(put.mock.calls.at(-1)).toEqual([4, [tab("third")]]);
  });
});

/** An owner that keeps what is put: compare-and-set, and a read waits for a newer document. */
function ownerMock(initial: SharedLayout = emptyDoc(0)) {
  let stored = initial;
  const named = new Set(ids(initial));
  let saved = deferred<void>();
  const transport = (offline: () => string | null = () => null) => ({
    get: async (after: number | null) => {
      while (after === stored.revision) await saved.promise;
      return stored;
    },
    put: async (base: number, tabs: SharedTab[]) => {
      const code = offline();
      if (code) throw Object.assign(new Error(code), { code });
      if (base !== stored.revision) return { layout: stored, conflict: true };
      stored = { ...emptyDoc(base + 1), tabs };
      for (const id of ids(stored)) named.add(id);
      saved.resolve();
      saved = deferred<void>();
      return { layout: stored, conflict: false };
    },
  });
  const running = new Set(["a", "b", "c", "near", "offline", "mine", "other"]);
  return { transport, stored: () => stored, running, named };
}

const pane = (id: string): SharedPane => ({ type: "leaf", leafId: `leaf-${id}`, backendSessionId: id });
const paneTab = (id: string, tree: SharedPane = pane(id)): SharedTab =>
  ({ id: `tab-${id}`, kind: "terminal", label: id, pinned: false, paneTree: tree });
const split = (first: SharedPane, second: SharedPane): SharedPane =>
  ({ type: "split", direction: "vertical", ratio: 0.5, first, second });
const row = (sessionId: string, running = true) => ({ sessionId, running, held: false, inWorktree: true });
/** A complete answer to "which sessions run", all of them in this worktree, with no end on record. */
const listed = (...sessionIds: string[]): OwnerSessionList =>
  ({ rows: sessionIds.map((id) => row(id)), complete: true, ended: new Set() });
const idsOf = (tabs: SharedTab[]) => ids({ ...emptyDoc(0), tabs });
const ids = (doc: SharedLayout) => doc.tabs.flatMap((tab) => {
  const walk = (node: SharedPane): string[] =>
    node.type === "leaf" ? [node.backendSessionId] : [...walk(node.first), ...walk(node.second)];
  return tab.paneTree ? walk(tab.paneTree) : [tab.id];
}).sort();

/** The owner's list of `running`; a complete one also says which of them no document ever named. */
function listingOf(owner: ReturnType<typeof ownerMock>, running: ReadonlySet<string>, background: ReadonlySet<string> = new Set()) {
  return (complete: boolean): OwnerSessionList => ({
    rows: [...running].map((id) => ({
      ...row(id), background: background.has(id), awaitsTab: complete && !owner.named.has(id) && !background.has(id),
    })),
    complete,
    ended: new Set(),
  });
}

/** One window on the owner: what it shows follows what is applied to it. */
function windowOn(
  owner: ReturnType<typeof ownerMock>,
  initial: SharedTab[] = [],
  offline?: () => string | null,
  options: Partial<LayoutSyncLoopOptions> = {},
) {
  const shown = { tabs: initial };
  const loop = createLayoutSyncLoop({
    isPaired: options.isPaired ?? true,
    transport: options.transport ?? owner.transport(offline),
    // Whatever does not run was closed there.
    ownerSessions: options.ownerSessions ?? (async (asked) =>
      ({ ...listed(...owner.running), ended: new Set([...asked].filter((id) => !owner.running.has(id))) })),
    canSeed: options.canSeed ?? (() => true),
    placesTabless: options.placesTabless,
    readLocal: () => shown.tabs,
    applyRemote: (doc) => { shown.tabs = doc.tabs; },
    onError: options.onError,
    start: options.start,
    published: options.published,
    resume: options.resume,
    onDocument: options.onDocument,
    ownerEpoch: options.ownerEpoch,
  });
  return { loop, shown, edit: (tabs: SharedTab[]) => { shown.tabs = tabs; loop.localChanged(); } };
}

describe("a pane whose session the owner gave a new id, in a document from before that", () => {
  const leaf = (leafId: string, backendSessionId: string): SharedPane => ({ type: "leaf", leafId, backendSessionId });
  /** Where the owner puts a session that no window placed. */
  const byOwner = (id: string): SharedTab => ({ id: `tab:owner-${id}`, kind: "terminal", label: "Terminal", pinned: false, paneTree: leaf(`pane:owner-${id}`, id) });
  const at = (tab: string, id: string) => paneTab(tab, leaf("leaf-k", id));
  const twice = [byOwner("old"), at("k", "old")];

  it("keeps its tab when it had another place before", () => {
    const { tabs, view } = mergeLayouts({ base: twice, seen: twice, mine: [at("k", "new")], theirs: [at("k", "old")] });
    expect(tabs).toEqual([at("k", "new")]);
    expect(view).toEqual([at("k", "new")]);
  });

  it("goes where another window moved it", () => {
    const moved = [at("m", "old"), paneTab("b")];
    expect(mergeLayouts({ base: twice, seen: twice, mine: [at("k", "new")], theirs: moved }).tabs).toEqual(moved);
  });

  it("is in one tab after the owner lost the documents that had it", () => {
    const mine = [at("k", "new")];
    const theirs = [paneTab("m", leaf("leaf-m", "old"))];
    const shownSince: [string, string][] = [["tab-k\0leaf-k", "old"], ["tab:owner-old\0pane:owner-old", "old"]];
    expect(mergeLayouts({ base: mine, seen: mine, mine, shownSince, isBegunAgain: true, theirs }).tabs).toEqual(theirs);
  });

  it("is not taken for the one that was attached in its place and runs beside it", () => {
    const base = [at("k", "other")];
    const theirs = [at("k", "other"), paneTab("m", leaf("leaf-m", "old"))];
    const shownSince: [string, string][] = [["tab-k\0leaf-k", "old"]];
    const { tabs } = mergeLayouts({ base, seen: base, mine: [at("k", "next")], shownSince, theirs, isFormer: () => false });
    expect(tabs.map(({ id }) => id)).toEqual(["tab-k", "tab-m"]);
  });

  it.each([
    ["where it was", [at("k", "old")]],
    ["where the owner had put it", [byOwner("old")]],
    ["in the tab another window moved it to", [at("m", "old")]],
    ["under its new id", [at("m", "new")]],
  ])("stays closed when somebody closed it, %s", (_where, theirs) => {
    const shownSince: [string, string][] = [["tab-k\0leaf-k", "new"]];
    expect(mergeLayouts({ base: twice, seen: twice, mine: [], shownSince, theirs }).view).toEqual([]);
    // Another pane that stays says nothing about it.
    const others = [...twice, paneTab("o", leaf("leaf-o", "other"))];
    expect(mergeLayouts({
      base: others, seen: others, mine: [paneTab("o", leaf("leaf-o", "other-new"))], shownSince, theirs: [...theirs, others[2]],
    }).view.map(({ id }) => id)).toEqual(["tab-o"]);
  });

  it("keeps a running pane moved here under its former id, when its new id was shown since the last document", () => {
    const other = leaf("leaf-o", "other");
    const base = [at("k", "old"), paneTab("o", other)];
    const mine = [paneTab("o", split(other, leaf("leaf-k", "old")))];
    const shownSince: [string, string][] = [["tab-k\0leaf-k", "new"]];
    const { tabs } = mergeLayouts({ base, seen: base, mine, shownSince, theirs: [at("k", "new"), base[1]] });
    expect(tabs).toEqual([paneTab("o", split(other, leaf("leaf-k", "new")))]);
  });

  it("stays closed when the owner had put it in a tab itself and renamed it there before this window heard of either", () => {
    const base = [at("k", "old")];
    const theirs = [{ ...byOwner("old"), paneTree: leaf("pane:owner-old", "new") }];
    expect(mergeLayouts({ base, seen: base, mine: [], theirs }).view).toEqual([]);
  });

  it("keeps the owner's restarted pane in the document when this window moved it and has only a local id", () => {
    const base = [at("k", "old")];
    const mine = [at("m", "local-1")];
    const theirs = [{ ...byOwner("old"), paneTree: leaf("pane:owner-old", "new") }];
    const { tabs } = mergeLayouts({ base, seen: base, mine, theirs, isLocalId: (id) => id.startsWith("local-") });
    expect(tabs).toEqual(theirs);
  });

  it("stays closed when the owner placed and renamed a session known here only from shownSince", () => {
    const base = [at("k", "old")];
    const shownSince: [string, string][] = [["tab-k\0leaf-k", "new1"]];
    const theirs = [{ ...byOwner("new1"), paneTree: leaf("pane:owner-new1", "new2") }];
    expect(mergeLayouts({ base, seen: base, mine: [], shownSince, theirs }).view).toEqual([]);
  });
});

describe("a browser pane moved to another tab and back while the put is on its way", () => {
  const browser: SharedPane = { type: "leaf", leafId: "leaf-web", backendSessionId: "", paneKind: "browser", browserId: "b1", url: "https://a.test/" };
  const before = [paneTab("a", split(pane("a"), browser)), paneTab("b")];
  const moved = [paneTab("a"), paneTab("b", split(pane("b"), browser))];
  const placesOf = (tabs: SharedTab[]) => tabs.filter((tab) => JSON.stringify(tab.paneTree).includes("leaf-web")).map(({ id }) => id);

  it("is back in the tab it came from", () => {
    expect(placesOf(mergeLayouts({ base: before, seen: moved, offered: [moved], mine: before, theirs: moved }).tabs)).toEqual(["tab-a"]);
  });

  it("stays closed when another window closed it, and where another window moved it", () => {
    const closed = [paneTab("a"), paneTab("b")];
    expect(placesOf(mergeLayouts({ base: before, seen: before, mine: before, theirs: closed }).tabs)).toEqual([]);
    expect(placesOf(mergeLayouts({ base: before, seen: before, mine: before, theirs: moved }).tabs)).toEqual(["tab-b"]);
  });

  it("stays closed when closed here while another window moved it, without closing moved or unseen panes", () => {
    const closed = [paneTab("a"), paneTab("b")];
    expect(placesOf(mergeLayouts({ base: before, seen: before, mine: closed, theirs: moved }).tabs)).toEqual([]);

    const file: SharedPane = { type: "leaf", leafId: "leaf-file", backendSessionId: "", paneKind: "file", fileRelPath: "a.ts" };
    const withFile = [paneTab("a", split(pane("a"), file))];
    const movedFile = [paneTab("a"), paneTab("b", file)];
    expect(mergeLayouts({ base: withFile, seen: withFile, mine: [paneTab("a")], theirs: movedFile }).tabs).toEqual([paneTab("a")]);

    // Never shown here: must not be closed.
    expect(placesOf(mergeLayouts({ base: closed, seen: closed, mine: closed, theirs: moved }).tabs)).toEqual(["tab-b"]);
    // Moved here to another tab rather than closed: must not be closed.
    const movedHere = [paneTab("a"), paneTab("b"), paneTab("c", browser)];
    expect(placesOf(mergeLayouts({ base: before, seen: before, mine: movedHere, theirs: moved }).tabs)).toContain("tab-b");
    // Shared default leaf ids in another tab are distinct panes, not the closed one.
    const sharedFileA: SharedPane = { type: "leaf", leafId: "leaf-init", backendSessionId: "", paneKind: "file", fileRelPath: "a.ts" };
    const sharedFileB: SharedPane = { type: "leaf", leafId: "leaf-init", backendSessionId: "", paneKind: "file", fileRelPath: "b.ts" };
    expect(mergeLayouts({ base: [paneTab("a", sharedFileA)], seen: [paneTab("a", sharedFileA)], mine: [], theirs: [paneTab("b", sharedFileB)] }).tabs)
      .toEqual([paneTab("b", sharedFileB)]);
  });

  it("stays in one tab when moved to different tabs in two windows", () => {
    const movedHere = [paneTab("a"), paneTab("b"), paneTab("c", browser)];
    expect(placesOf(mergeLayouts({ base: before, seen: before, mine: movedHere, theirs: moved }).tabs)).toEqual(["tab-b"]);
  });
});

describe("edits of two windows in one document", () => {
  it("keeps a pane closed that was moved here while its process still ends", () => {
    const base = [paneTab("a", split(pane("s1"), pane("s2")))];
    const { tabs } = mergeLayouts({
      base, seen: base, mine: [paneTab("a", pane("s1")), paneTab("b", pane("s2"))], theirs: [paneTab("a", pane("s1"))], confirm: () => "live",
    });
    expect(tabs).toEqual([paneTab("a", pane("s1"))]);
  });

  it("keeps two ratios of one tab that two windows changed", () => {
    const at = (ratio: number, first: SharedPane, second: SharedPane): SharedPane => ({ type: "split", direction: "vertical", ratio, first, second });
    const tree = (outer: number, inner: number, last = "s3") => at(outer, pane("s1"), at(inner, pane("s2"), { type: "leaf", leafId: "leaf-s3", backendSessionId: last }));
    const base = [paneTab("a", tree(0.5, 0.5))];
    const merge = (mine: SharedPane, theirs: SharedPane) => mergeLayouts({ base, seen: base, mine: [paneTab("a", mine)], theirs: [paneTab("a", theirs)] }).tabs;
    expect(merge(tree(0.3, 0.5), tree(0.5, 0.7))).toEqual([paneTab("a", tree(0.3, 0.7))]);
    expect(merge(tree(0.5, 0.7), tree(0.3, 0.5, "s3-restarted"))).toEqual([paneTab("a", tree(0.3, 0.7, "s3-restarted"))]);
    // The same ratio changed on both sides stays as the document has it.
    expect(merge(tree(0.3, 0.7), tree(0.4, 0.5))).toEqual([paneTab("a", tree(0.4, 0.7))]);
  });

  it("goes on from a put without an answer that the document has", () => {
    const tab = (fields: Partial<SharedTab>, ratio: number) => [{ ...paneTab("a", { type: "split", direction: "vertical", ratio, first: pane("s1"), second: pane("s2") }), ...fields }];
    const base = tab({}, 0.5);
    const sent = tab({ label: "once", customLabel: "once", pinned: true }, 0.3);
    const mine = tab({ label: "twice", customLabel: "" }, 0.7);
    // Another desktop opened a tab on top of it.
    const merge = (theirs: SharedTab[]) => mergeLayouts({ base, seen: base, offered: [sent], mine, theirs: [...theirs, paneTab("b")] }).tabs[0];
    expect(merge(sent)).toEqual({ ...mine[0], unpinned: true });
    // What another desktop changed since stays.
    expect(merge(tab({ label: "other", customLabel: "other" }, 0.4))).toEqual(tab({ label: "other", customLabel: "other" }, 0.4)[0]);
  });

  it("orders tabs as they lay beside one that was closed here or came from both sides", () => {
    const tabs = (...names: string[]) => names.map((name) => paneTab(name));
    const order = (input: Parameters<typeof mergeLayouts>[0]) => mergeLayouts(input).tabs.map((tab) => tab.label).join("");
    const abc = tabs("a", "b", "c");
    // A browser tab opened between two others.
    const web: SharedTab = { id: "tab-w", kind: "browser", label: "w", pinned: false, paneTree: null, content: { paneKind: "browser", url: "https://w.test/" } };
    expect(order({ base: tabs("a", "b"), seen: tabs("a", "b"), mine: [...tabs("a"), web, ...tabs("b")], theirs: tabs("a", "b", "x") })).toBe("awbx");
    // c was closed here behind the new tab n, and another desktop has a pane in it.
    expect(order({ base: abc, seen: abc, mine: tabs("a", "b", "n"), order: ["tab-a", "tab-b", "tab-c", "tab-n"], theirs: abc.map((tab) =>
      (tab.label === "c" ? { ...tab, paneTree: split(pane("c"), pane("other")) } : tab)) })).toBe("abcn");
    // b was moved before c, and then c was closed here.
    expect(order({ base: abc, seen: abc, mine: tabs("b", "n"), order: ["tab-b", "tab-a", "tab-c", "tab-n"], theirs: abc.map((tab) =>
      (tab.label === "b" ? tab : { ...tab, paneTree: split(pane(tab.label), pane(`${tab.label}2`)) })) })).toBe("bacn");
    // c was closed here in front of the new n, and x came before c there.
    expect(order({ base: tabs("a", "c"), seen: tabs("a", "c"), mine: tabs("a", "n"), order: ["tab-a", "tab-c", "tab-n"], theirs: tabs("a", "x", "c") })).toBe("axn");
    // c was moved behind a here and then closed.
    expect(order({ base: tabs("c", "b", "a"), seen: tabs("c", "b", "a"), mine: tabs("a", "n"), order: ["tab-b", "tab-a", "tab-c", "tab-n"], theirs: tabs("c", "b", "a") })).toBe("an");
    // c came with a put that got no answer, and was moved to the front since.
    expect(order({ base: tabs("a", "b"), seen: tabs("a", "b"), offered: [abc], mine: tabs("c", "a", "b"), theirs: tabs("a", "b", "c", "x") })).toBe("cabx");
    // a has only a pane that waits for its id, and x was opened behind it there.
    const waiting = { ...paneTab("a"), paneTree: { type: "leaf", leafId: "leaf-new", backendSessionId: "local-1" } as const };
    expect(mergeLayouts({ base: tabs("a"), seen: tabs("a"), mine: [waiting], theirs: tabs("a", "x"), isLocalId: (id) => id.startsWith("local-") })
      .view.map((tab) => tab.label).join("")).toBe("ax");
    // n was opened here, a put without an answer brought it there, and c was moved before it since.
    expect(order({ base: abc, seen: abc, mine: tabs("c", "n", "a", "b"), theirs: tabs("a", "b", "c", "n") })).toBe("cnab");
    // n was there before b was moved behind it, and the owner has it by now too.
    expect(order({ base: abc, seen: abc, seenOrder: ["tab-a", "tab-b", "tab-c", "tab-n"], mine: tabs("a", "c", "n", "b"), theirs: tabs("a", "b", "c", "n") })).toBe("acnb");
    // n came from the owner's list and was moved here before any document named it.
    expect(order({ base: abc, seen: abc, movedHere: ["tab-n"], mine: tabs("n", "a", "b", "c"), theirs: tabs("a", "b", "c", "n") })).toBe("nabc");
  });

  it("keeps a tab moved before another when it was already open beside it before the document had it", () => {
    const tabs = (...names: string[]) => names.map((name) => paneTab(name));
    const order = (input: Parameters<typeof mergeLayouts>[0]) => mergeLayouts(input).tabs.map((tab) => tab.label).join("");
    expect(order({
      base: tabs("a"), seen: tabs("a"), seenOrder: ["tab-a", "tab-n"], mine: tabs("n", "a"), theirs: tabs("a", "n"),
    })).toBe("na");
  });

  it("leaves a pane where another window put it back, also in the tab the owner gives it", () => {
    const back: SharedTab = { ...paneTab("s"), id: "tab:owner-s", paneTree: { type: "leaf", leafId: "pane:owner-s", backendSessionId: "s" } };
    const base = [paneTab("a", split(pane("x"), pane("s")))];
    const theirs = [paneTab("a", pane("x")), back];
    expect(mergeLayouts({ base, seen: base, mine: [paneTab("a", pane("x")), paneTab("b", pane("s"))], theirs }).tabs).toEqual(theirs);
  });

  it("asks the owner whether an unknown id is an earlier one of the pane or a new session", () => {
    const base = [paneTab("a", split(pane("s1"), pane("s2")))];
    const moved = (id: string) => [paneTab("a", pane("s2")), paneTab("b", { type: "leaf", leafId: "leaf-moved", backendSessionId: id })];
    const merge = (isFormer: boolean) => mergeLayouts({
      base, seen: base, offered: [moved("s1")], mine: moved("s1-once"), isFormer: () => isFormer,
      theirs: [paneTab("a", split({ type: "leaf", leafId: "leaf-s1", backendSessionId: "s1-twice" }, pane("s2")))],
    }).tabs;
    expect(merge(true)).toEqual(moved("s1-twice"));
    expect(merge(false)).toEqual(moved("s1-once"));
  });
});

describe("a tab that changed here before the owner had the change", () => {
  beforeEach(() => { vi.useFakeTimers(); });
  afterEach(() => { vi.useRealTimers(); });

  /** What the owner holds once each of `edits` was made here without reaching it, and `theirs` was written there. */
  async function afterwards(old: SharedTab[], edits: SharedTab[][], theirs: SharedTab[]) {
    const owner = ownerMock({ ...emptyDoc(1), tabs: old });
    let isAway = false;
    const one = windowOn(owner, old, () => (isAway ? "TIMEOUT" : null));
    await pass(one.loop);
    isAway = true;
    for (const edit of edits) {
      one.edit(edit);
      await pass(one.loop);
    }
    owner.running.delete("gone");
    await owner.transport().put(1, theirs);
    isAway = false;
    await pass(one.loop);
    await pass(one.loop);
    expect(one.shown.tabs).toEqual(owner.stored().tabs);
    return owner.stored().tabs;
  }

  it("keeps its new name when its last pane ended here and another window has one in it", async () => {
    const named = (customLabel: string, tree: SharedPane) => ({ ...paneTab("a", tree), customLabel });
    // Both changes come before the window publishes.
    const owner = ownerMock({ ...emptyDoc(1), tabs: [named("old", pane("a")), web("w")] });
    const one = windowOn(owner, owner.stored().tabs);
    await pass(one.loop);
    one.edit([named("new", pane("a")), web("w")]);
    one.edit([web("w")]);
    await owner.transport().put(1, [named("old", split(pane("a"), pane("b"))), web("w")]);
    await pass(one.loop);
    expect(owner.stored().tabs).toEqual([named("new", pane("b")), web("w")]);
  });

  it("keeps a pane that runs another session now, although the owner gave the former one a new id", async () => {
    const moved = (id: string) => [paneTab("a", pane("b")), paneTab("c", { type: "leaf", leafId: "leaf-moved", backendSessionId: id })];
    const renamed: SharedPane = { type: "leaf", leafId: "leaf-gone", backendSessionId: "other" };
    const tabs = await afterwards([paneTab("a", split(pane("gone"), pane("b")))], [moved("gone"), moved("mine")], [paneTab("a", split(renamed, pane("b")))]);
    expect(idsOf(tabs)).toContain("mine");
  });
});

describe("a document begun again by a window that was away", () => {
  beforeEach(() => { vi.useFakeTimers(); });
  afterEach(() => { vi.useRealTimers(); });

  /** What the owner holds once a window that sent `edited` over `old` met `begun`, and `next` in the way of its put. */
  async function afterwards(old: SharedTab[], edited: SharedTab[], begun: SharedTab[], next?: SharedTab[]) {
    let stored: SharedLayout = { ...emptyDoc(1), startId: "one", tabs: old };
    let between = next;
    const one = windowOn(ownerMock(), old, undefined, { transport: {
      get: async () => stored,
      put: async (base, tabs) => {
        if (stored.startId === "two" && between) {
          stored = { ...stored, revision: stored.revision + 1, tabs: between };
          between = undefined;
        }
        if (base !== stored.revision) return { layout: stored, conflict: true };
        stored = { ...stored, revision: base + 1, tabs };
        return { layout: stored, conflict: false };
      },
    } });
    await pass(one.loop);
    one.edit(edited);
    await pass(one.loop);
    expect(stored.tabs).toEqual(edited);
    stored = { ...emptyDoc(1), startId: "two", tabs: begun };
    await pass(one.loop);
    await pass(one.loop);
    expect(one.shown.tabs).toEqual(stored.tabs);
    return stored.tabs;
  }
  const at = (ratio: number) => [paneTab("a", { type: "split", direction: "vertical", ratio, first: pane("a"), second: pane("b") })];

  it("gets the ratio of a split back", async () => {
    expect(await afterwards(at(0.5), at(0.3), at(0.5))).toEqual(at(0.3));
    // One this window never had is not older.
    expect(await afterwards(at(0.5), at(0.3), at(0.6))).toEqual(at(0.6));
  });

  it("gets the tab of a pane back", async () => {
    const moved = [paneTab("a"), paneTab("b")];
    expect(await afterwards(at(0.5), moved, at(0.5))).toEqual(moved);
  });

  it("gets the tab back of a pane that was moved while a document without its old tab was being shown", async () => {
    const old = [paneTab("t", split(pane("a"), pane("b"))), web("w")];
    const edited = [paneTab("t", pane("a")), web("w"), paneTab("u", pane("b"))];
    let stored: SharedLayout = { ...emptyDoc(3), startId: "one", tabs: old };
    let between: SharedTab[] | undefined = old;
    let isMoving = false;
    const shown = { tabs: old };
    const loop = createLayoutSyncLoop({
      isPaired: true,
      transport: {
        get: async () => stored,
        put: async (base, tabs) => {
          // Another window that was away brings the old tab back first.
          if (between) {
            stored = { ...stored, revision: stored.revision + 1, tabs: between };
            between = undefined;
          }
          if (base !== stored.revision) return { layout: stored, conflict: true };
          stored = { ...stored, revision: base + 1, tabs };
          return { layout: stored, conflict: false };
        },
      },
      ownerSessions: async () => listed("a", "b"),
      canSeed: () => true,
      readLocal: () => shown.tabs,
      applyRemote: async (doc) => {
        shown.tabs = doc.tabs;
        await Promise.resolve();
        if (isMoving) shown.tabs = edited;
        isMoving = false;
        return doc.tabs;
      },
    });
    await pass(loop);
    expect(shown.tabs).toEqual(old);
    stored = { ...emptyDoc(1), startId: "two", tabs: [web("w")] };
    isMoving = true;
    await pass(loop);
    await pass(loop);
    for (const tabs of [stored.tabs, shown.tabs]) {
      expect(tabs.find(({ id }) => id === "tab-t")?.paneTree).toEqual(pane("a"));
      expect(tabs.find(({ id }) => id === "tab-u")?.paneTree).toEqual(pane("b"));
    }
  });

  it("leaves a tab unpinned that came back after its pin was taken off, also where it was known as pinned", async () => {
    const owner = ownerMock({ ...emptyDoc(1), tabs: [{ ...paneTab("a"), pinned: true }, web("w")] });
    const [one, two] = [windowOn(owner, owner.stored().tabs), windowOn(owner, owner.stored().tabs)];
    await pass(one.loop);
    await pass(two.loop);
    // The only pane of the tab is replaced: the owner drops the tab, and the split is sent without the pin.
    owner.running.delete("a");
    await owner.transport().put(owner.stored().revision, [web("w")]);
    await pass(two.loop);
    one.edit([paneTab("a", pane("b")), web("w")]);
    await pass(one.loop);
    await pass(two.loop);
    await pass(one.loop);
    for (const tabs of [owner.stored().tabs, one.shown.tabs, two.shown.tabs]) expect(tabs.find(({ id }) => id === "tab-a")?.pinned).toBe(false);
  });

  it("leaves a tab unpinned that a window which had not heard of it brought back pinned", async () => {
    const owner = ownerMock({ ...emptyDoc(1), tabs: [{ ...paneTab("a"), pinned: true }, web("w")] });
    const [one, two] = [windowOn(owner, owner.stored().tabs), windowOn(owner, owner.stored().tabs)];
    await pass(one.loop);
    await pass(two.loop);
    one.edit([paneTab("a"), web("w")]);
    await pass(one.loop);
    owner.running.delete("a");
    await owner.transport().put(owner.stored().revision, [web("w")]);
    await pass(one.loop);
    two.edit([{ ...paneTab("a", pane("b")), pinned: true }, web("w")]);
    for (const { loop } of [two, one, two]) await pass(loop);
    for (const tabs of [owner.stored().tabs, one.shown.tabs, two.shown.tabs]) expect(tabs.find(({ id }) => id === "tab-a")?.pinned).toBe(false);
  });

  it("leaves a tab pinned that another window pinned while its last pane was moved away here", async () => {
    const owner = ownerMock({ ...emptyDoc(1), tabs: [...at(0.5), web("w")] });
    const one = windowOn(owner, owner.stored().tabs);
    await pass(one.loop);
    // Each moved one of the two panes to a tab of its own, so that the tab ends here.
    one.edit([paneTab("a", pane("b")), paneTab("c", pane("a")), web("w")]);
    await owner.transport().put(owner.stored().revision, [{ ...paneTab("a"), pinned: true }, paneTab("d", pane("b")), web("w")]);
    await pass(one.loop);
    // Another window split the tab before it heard of the move.
    await owner.transport().put(owner.stored().revision, [{ ...paneTab("a", pane("e")), pinned: true }, ...owner.stored().tabs]);
    await pass(one.loop);
    for (const tabs of [owner.stored().tabs, one.shown.tabs]) expect(tabs.find(({ id }) => id === "tab-a")?.pinned).toBe(true);
  });

  it("follows a pane to another tab that the owner restarted twice since, under an id nobody here heard of", () => {
    const as = (backendSessionId: string): SharedPane => ({ type: "leaf", leafId: "leaf-b", backendSessionId });
    const base = [paneTab("a", split(pane("a"), as("b")))];
    const theirs = [paneTab("a"), paneTab("b", as("b-3"))];
    expect(mergeLayouts({ base, seen: base, mine: [paneTab("a", split(pane("a"), as("b-2")))], theirs }).tabs).toEqual(theirs);
  });

  it("gets the tab of a pane back that its session left under another id", async () => {
    const renamed: SharedPane = { type: "leaf", leafId: "leaf-b", backendSessionId: "b-2" };
    const moved = [paneTab("a"), paneTab("b", renamed)];
    expect(await afterwards(at(0.5), moved, [paneTab("a", split(pane("a"), renamed))])).toEqual(moved);
  });

  it("gets the tab of a pane back that only a later revision names", async () => {
    const moved = [paneTab("a"), paneTab("b")];
    expect(await afterwards(at(0.5), moved, [web("w")], [web("w"), ...at(0.5)])).toEqual(expect.arrayContaining(moved));
  });

  it("gets the tab of a pane back that the owner placed before another window did", async () => {
    const moved = [paneTab("a"), paneTab("b")];
    const placed: SharedTab = { ...paneTab("b", { type: "leaf", leafId: "pane:owner-b", backendSessionId: "b" }), id: "tab:owner-b" };
    expect(await afterwards(at(0.5), moved, [placed], at(0.5))).toEqual(moved);
  });

  it("leaves a pane where a later revision has it, so that two windows do not take it from each other", async () => {
    const [first, moved] = [at(0.5), [paneTab("a"), paneTab("c", pane("b"))]];
    const begun = [paneTab("c", pane("b"))];
    const next = [...begun.slice(1), paneTab("a", split(pane("a"), pane("b")))];
    expect(await afterwards(first, moved, begun, next)).toEqual(next);
  });

  it("gets the name of a tab back that only a later revision brings", async () => {
    const named = (customLabel: string) => ({ ...paneTab("a"), customLabel });
    expect(await afterwards([named("old"), web("w")], [named("new"), web("w")], [web("w")], [web("w"), named("old")]))
      .toEqual(expect.arrayContaining([named("new")]));
  });
});

describe("layouts that converge", () => {
  beforeEach(() => { vi.useFakeTimers(); });
  afterEach(() => { vi.useRealTimers(); });
  const settle = () => vi.advanceTimersByTimeAsync(3_000);

  it("sends the names that an older owner dropped once another run of it answers", async () => {
    const owner = ownerMock({ ...emptyDoc(1), tabs: [paneTab("a")] });
    const transport = owner.transport();
    let epoch = "1";
    let puts = 0;
    const one = windowOn(owner, [], undefined, {
      ownerEpoch: () => epoch,
      transport: {
        get: transport.get,
        put: (base, tabs) => {
          puts += 1;
          return transport.put(base, epoch === "1" ? tabs.map(({ customLabel: _dropped, ...tab }) => tab) : tabs);
        },
      },
    });
    const otherWrites = () => transport.put(owner.stored().revision, owner.stored().tabs);
    void one.loop.start();
    await settle();
    one.edit([{ ...paneTab("a"), customLabel: "logs" }]);
    await settle();
    await otherWrites();
    await settle();
    expect(owner.stored().tabs).toEqual([paneTab("a")]);
    expect(puts).toBe(1);

    epoch = "2";
    await otherWrites();
    await settle();
    expect(owner.stored().tabs).toEqual([{ ...paneTab("a"), customLabel: "logs" }]);
    expect(puts).toBe(2);
    one.loop.stop();
  });

  it("takes a paired client's first document and shows it to a third machine", async () => {
    const owner = ownerMock();
    let local = [paneTab("mine"), paneTab("gone")];
    const applied: SharedLayout[] = [];
    const loop = createLayoutSyncLoop({
      isPaired: true,
      transport: owner.transport(),
      ownerSessions: async () => ({ rows: [row("mine"), row("other"), row("gone", false)], complete: true, ended: new Set(["gone"]) }),
      canSeed: () => true,
      readLocal: () => local,
      applyRemote: (doc) => { applied.push(doc); local = doc.tabs; },
    });
    void loop.start();
    await settle();
    loop.localChanged();
    await settle();
    const third = windowOn(owner);
    void third.loop.start();
    await settle();

    expect(ids(owner.stored())).toEqual(["mine", "other"]);
    expect(ids({ ...owner.stored(), tabs: third.shown.tabs })).toEqual(["mine", "other"]);
    expect(ids({ ...owner.stored(), tabs: local })).toEqual(["mine", "other"]);
    loop.stop();
    third.loop.stop();
  });

  it("publishes what runs while another pane is still starting, and writes nothing when nothing runs", async () => {
    const owner = ownerMock();
    owner.running.clear();
    const one = windowOn(owner, [paneTab("a", pane(""))]);
    void one.loop.start();
    await settle();
    expect(owner.stored().revision).toBe(0);
    expect(one.shown.tabs).toEqual([paneTab("a", pane(""))]);

    owner.running.add("b");
    one.edit(one.shown.tabs);
    await settle();
    expect(ids(owner.stored())).toEqual(["b"]);
    expect(idsOf(one.shown.tabs)).toEqual(["", "b"]);

    owner.running.add("a");
    one.edit(one.shown.tabs.map((tab) => (tab.id === "tab-a" ? paneTab("a", pane("a")) : tab)));
    await settle();
    expect(ids(owner.stored())).toEqual(["a", "b"]);
    one.loop.stop();
  });

  it("leaves out a pane another machine closed after its put answer was lost", async () => {
    const owner = ownerMock({ ...emptyDoc(1), tabs: [paneTab("a")] });
    const transport = owner.transport();
    let lose = false;
    const one = windowOn(owner, [], undefined, {
      transport: {
        // The window hears of the other machine's documents only through the conflict.
        get: async (after) => (after === null ? transport.get(after) : new Promise<SharedLayout>(() => {})),
        put: async (base, tabs) => {
          const answer = await transport.put(base, tabs);
          if (!lose) return answer;
          lose = false;
          throw Object.assign(new Error("TIMEOUT"), { code: "TIMEOUT" });
        },
      },
    });
    void one.loop.start();
    await settle();
    lose = true;
    owner.running.add("closed").add("fresh");
    one.edit([paneTab("a"), paneTab("closed"), paneTab("fresh")]);
    await vi.advanceTimersByTimeAsync(300);
    expect(ids(owner.stored())).toEqual(["a", "closed", "fresh"]);
    owner.running.delete("closed");
    await transport.put(2, [paneTab("a"), paneTab("fresh")]);
    await settle();

    expect(ids(owner.stored())).toEqual(["a", "fresh"]);
    expect(idsOf(one.shown.tabs)).toEqual(["a", "fresh"]);
    one.loop.stop();
  });

  it("writes a fresh first document after the owner lost its layout, without closed panes", async () => {
    let owner = ownerMock({ ...emptyDoc(2), tabs: [paneTab("a"), paneTab("closed")] });
    let wake!: (doc: SharedLayout) => void;
    const lost = new Promise<SharedLayout>((resolve) => { wake = resolve; });
    let reads = 0;
    let local = [paneTab("a"), paneTab("closed")];
    const loop = createLayoutSyncLoop({
      isPaired: true,
      transport: {
        get: async (after) => {
          reads += 1;
          if (reads === 1) return owner.stored();
          if (reads === 2) return lost;
          return owner.transport().get(after);
        },
        put: (baseRevision, tabs) => owner.transport().put(baseRevision, tabs),
      },
      ownerSessions: async () => ({ ...listed("a"), ended: new Set(["closed"]) }),
      canSeed: () => true,
      readLocal: () => local,
      applyRemote: (doc) => { local = doc.tabs; },
    });
    void loop.start();
    await settle();
    owner = ownerMock();
    wake(emptyDoc(0));
    await settle();
    loop.localChanged();
    await settle();

    expect(ids(owner.stored())).toEqual(["a"]);
    loop.stop();
  });

  it("maps the owner's session list to the worktree it belongs to", () => {
    const listed = (sessionId: string, cwd: string, extra: object = {}) =>
      ({ target: { sessionId }, cwd, worktree: null, running: true, providerSession: null, ...extra });
    const rows = [
      listed("main", "/repo/src"),
      listed("outside", "/other"),
      listed("managed", "/repo/.ferryx-worktrees/ws/x", { worktree: { wsId: "ws", slug: "x" } }),
      listed("failed", "/repo", { running: false, continuity: { state: "failed", owned: true, recoveredFrom: "old" } }),
    ] as unknown as Parameters<typeof ownerLayoutSessions>[0];

    expect(ownerLayoutSessions(rows, "main", "/repo").map((item) => [item.sessionId, item.inWorktree, item.held]))
      .toEqual([["main", true, false], ["outside", false, false], ["managed", false, false], ["failed", true, true]]);
    expect(ownerLayoutSessions(rows, "wt:x", "/repo")[2].inWorktree).toBe(true);
  });

  it("keeps an unnamed pane started while the session list was being read, out of the document", async () => {
    const owner = ownerMock({ ...emptyDoc(1), tabs: [paneTab("a")] });
    const one = windowOn(owner, [], undefined, {
      ownerSessions: async () => {
        if (!one.shown.tabs.some((tab) => tab.id === "tab-daemon-session:new")) {
          one.shown.tabs = [...one.shown.tabs, paneTab("daemon-session:new")];
        }
        return listed("a", "b");
      },
    });
    // A pane that only this window knows makes the first read ask for the list.
    one.shown.tabs = [paneTab("a"), paneTab("b")];
    void one.loop.start();
    await settle();

    expect(ids(owner.stored())).toEqual(["a", "b"]);
    expect(idsOf(one.shown.tabs)).toEqual(["a", "b", "daemon-session:new"]);
    one.loop.stop();
  });

  it("places relative and managed-worktree directories", () => {
    const listed = (sessionId: string, cwd: string) =>
      ({ target: { sessionId }, cwd, worktree: null, running: true, providerSession: null });
    const rows = [listed("dot", "."), listed("lane", "/repo/.ferryx-worktrees/ws/x/src"), listed("old", ".orca-worktrees/wt-x")] as unknown as
      Parameters<typeof ownerLayoutSessions>[0];
    expect(ownerLayoutSessions(rows, "main", "/repo").map((item) => item.inWorktree)).toEqual([true, false, false]);
    expect(ownerLayoutSessions(rows, "wt:x", "/repo").map((item) => item.inWorktree)).toEqual([false, true, true]);
  });

  it("takes a session opened in another folder with the same slug for one of that folder", () => {
    const listed = (sessionId: string, wsId: string, slug: string) =>
      ({ target: { sessionId }, cwd: "/gone", worktree: { wsId, slug }, running: true, providerSession: null });
    const rows = [listed("own", "ws", "feat"), listed("other", "old", "feat"), listed("deep", "ws", "fix/login")] as unknown as
      Parameters<typeof ownerLayoutSessions>[0];
    const inFolder = (folder: string) => {
      const path = `/repo/.ferryx-worktrees/${folder}`;
      const key = wireWorktreeKey({ identity: null, path }, "/repo", "ws")!;
      return ownerLayoutSessions(rows, key, "/repo", path).filter((item) => item.inWorktree).map((item) => item.sessionId);
    };
    expect(inFolder("old/feat")).toEqual(["other"]);
    expect(inFolder("ws/fix/login")).toEqual(["deep"]);
    expect(inFolder("ws/feat")).toEqual(["own"]);
  });

  it("tells two folders with the same slug apart by the directory of a session", () => {
    const rows = ["/repo/.ferryx-worktrees/old/feat/src", "/repo/.ferryx-worktrees/ws/feat"].map((cwd, index) =>
      ({ target: { sessionId: ["old", "ws"][index] }, cwd, worktree: null, running: true, providerSession: null })) as unknown as
      Parameters<typeof ownerLayoutSessions>[0];
    const listedIn = (key: string, path?: string) =>
      ownerLayoutSessions(rows, key, "/repo", path, path ? [path] : []).filter((item) => item.inWorktree).map((item) => item.sessionId);
    expect(listedIn("wt:feat", "/repo/.ferryx-worktrees/ws/feat")).toEqual(["ws"]);
    expect(listedIn("path:0123456789abcdef", "/repo/.ferryx-worktrees/old/feat")).toEqual(["old"]);
    // Without its own path the slug is all there is.
    expect(listedIn("wt:feat")).toEqual(["old", "ws"]);
  });

  it("tells a worktree apart by its own path, whatever way Windows spells it", () => {
    const at = (sessionId: string, cwd: string) =>
      ({ target: { sessionId }, cwd, worktree: null, running: true, providerSession: null });
    const inWorktree = (cwds: string[], ...where: [string, string, string?, string[]?]) =>
      ownerLayoutSessions(
        cwds.map((cwd, index) => at(`s${index}`, cwd)) as unknown as Parameters<typeof ownerLayoutSessions>[0], ...where,
      ).map((item) => item.inWorktree);

    const windows = ["c:\\repo\\SRC", "\\\\?\\C:\\Repo", "C:\\Repo2", "C:\\repo\\.ferryx-worktrees\\ws\\X\\src"];
    expect(inWorktree(windows, "main", "C:\\Repo")).toEqual([true, true, false, false]);
    expect(inWorktree(windows, "wt:x", "C:\\Repo", "\\\\?\\C:\\Repo\\.ferryx-worktrees\\ws\\x")).toEqual([false, false, false, true]);

    // The project's own root is a managed worktree of another checkout.
    const root = "/repo/.ferryx-worktrees/ws/lane";
    const nested = [`${root}/src`, "/repo/src", `${root}/.ferryx-worktrees/ws/deep`];
    expect(inWorktree(nested, "main", root)).toEqual([true, false, false]);
    expect(inWorktree(nested, "wt:deep", root)).toEqual([false, false, true]);

    // Letter case tells directories apart elsewhere, and a session belongs to the deepest worktree.
    expect(inWorktree(["/Repo", "/repo/lib"], "main", "/repo", "/repo", ["/repo", "/repo/lib"])).toEqual([false, false]);
  });

  it("neither waits for nor closes a pane that died without an owner id", async () => {
    const owner = ownerMock();
    owner.running.clear();
    owner.running.add("a");
    const one = windowOn(owner, [paneTab("a"), paneTab("refused", pane(""))]);
    void one.loop.start();
    await settle();

    expect(ids(owner.stored())).toEqual(["a"]);
    expect(one.shown.tabs.map((tab) => tab.id)).toEqual(["tab-a", "tab-refused"]);
    one.loop.stop();
  });

  it.each(["poll", "conflict"])("keeps both panes of two windows starting from revision 0 (%s)", async (path) => {
    const owner = ownerMock();
    // Nothing runs yet, so neither window writes a document before it opens its own pane.
    owner.running.clear();
    const one = windowOn(owner);
    const transport = owner.transport();
    let reads = 0;
    const two = windowOn(owner, [], undefined, {
      // On the conflict path the second window never hears of the first put by reading.
      transport: path === "poll" ? transport : {
        get: (after) => (++reads === 1 ? transport.get(after) : new Promise<SharedLayout>(() => {})),
        put: transport.put,
      },
    });
    void one.loop.start();
    void two.loop.start();
    await settle();
    expect(owner.stored().revision).toBe(0);
    owner.running.add("a");
    one.edit([paneTab("a")]);
    await vi.advanceTimersByTimeAsync(200);
    owner.running.add("b");
    two.edit([paneTab("b")]);
    await settle();
    await settle();

    expect(ids(owner.stored())).toEqual(["a", "b"]);
    expect(idsOf(two.shown.tabs)).toEqual(["a", "b"]);
    expect(idsOf(one.shown.tabs)).toEqual(["a", "b"]);
    one.loop.stop();
    two.loop.stop();
  });

  it("keeps a pane started while the loop was reading the session list", async () => {
    const owner = ownerMock({ ...emptyDoc(1), tabs: [paneTab("a")] });
    const shown = { tabs: [] as SharedTab[] };
    const transport = owner.transport();
    let reads = 0;
    const loop = createLayoutSyncLoop({
      isPaired: true,
      transport: {
        get: (after) => (++reads === 1 ? transport.get(after) : new Promise<SharedLayout>(() => {})),
        put: transport.put,
      },
      ownerSessions: async () => {
        shown.tabs = [...shown.tabs, paneTab("late")];
        return listed("a", "b", "near");
      },
      readLocal: () => shown.tabs,
      applyRemote: (doc) => { shown.tabs = doc.tabs; },
    });
    void loop.start();
    await settle();
    await transport.put(1, [paneTab("a"), paneTab("near")]);
    shown.tabs = [paneTab("a"), paneTab("b")];
    loop.localChanged();
    await settle();

    expect(ids(owner.stored())).toEqual(["a", "b", "late", "near"]);
    loop.stop();
  });

  it("publishes a split pane once its owner id arrives, without holding up the pane beside it", async () => {
    const owner = ownerMock();
    owner.running.clear();
    owner.running.add("a");
    const waiting = paneTab("a", split(pane("a"), { type: "leaf", leafId: "leaf-b", backendSessionId: "daemon-session:b" }));
    const one = windowOn(owner, [waiting]);
    void one.loop.start();
    await settle();
    expect(owner.stored().tabs).toEqual([paneTab("a")]);
    expect(one.shown.tabs).toEqual([waiting]);

    owner.running.add("b");
    one.edit([paneTab("a", split(pane("a"), pane("b")))]);
    await settle();
    expect(owner.stored().tabs).toEqual([paneTab("a", split(pane("a"), pane("b")))]);
    one.loop.stop();
  });

  it("joins a pane another window placed by session with the window that opened it", async () => {
    const owner = ownerMock();
    owner.running.clear();
    owner.running.add("x");
    const opener = windowOn(owner, [paneTab("x", pane("daemon-session:x"))], undefined, { canSeed: () => null });
    const other = windowOn(owner);
    void opener.loop.start();
    void other.loop.start();
    await settle();
    expect(owner.stored().tabs.map((tab) => tab.id)).toEqual(["tab:owner-x"]);

    opener.edit(opener.shown.tabs.map((tab) => (tab.id === "tab-x" ? paneTab("x") : tab)));
    await settle();
    expect(owner.stored().tabs).toEqual([paneTab("x")]);
    expect(opener.shown.tabs).toEqual([paneTab("x")]);
    expect(other.shown.tabs).toEqual([paneTab("x")]);
    opener.loop.stop();
    other.loop.stop();
  });

  it("publishes beside a pane only this window can show and never closes it", async () => {
    const owner = ownerMock();
    owner.running.clear();
    owner.running.add("a");
    const mail: SharedPane = { type: "leaf", leafId: "leaf-mail", backendSessionId: "" };
    const mailTab: SharedTab = { id: "mail", kind: "mail", label: "Mail", pinned: false, paneTree: null };
    const one = windowOn(owner, [paneTab("a", split(pane("a"), mail)), mailTab]);
    const two = windowOn(owner);
    void one.loop.start();
    void two.loop.start();
    await settle();
    expect(owner.stored().tabs).toEqual([paneTab("a")]);

    owner.running.add("b");
    two.edit([{ ...paneTab("a"), label: "renamed" }, paneTab("b")]);
    await settle();
    expect(ids(owner.stored())).toEqual(["a", "b"]);
    const [first] = one.shown.tabs;
    expect(first).toEqual({ ...paneTab("a", split(pane("a"), mail)), label: "renamed" });
    expect(one.shown.tabs.map((tab) => tab.id).sort()).toEqual(["mail", "tab-a", "tab-b"]);
    one.loop.stop();
    two.loop.stop();
  });

  it.each(["partial", "failed"])("neither closes nor publishes an unproven pane while the owner's list is %s", async (state) => {
    const owner = ownerMock({ ...emptyDoc(3), tabs: [paneTab("a")] });
    let answers = false;
    const onError = vi.fn();
    const one = windowOn(owner, [paneTab("a"), paneTab("stale"), paneTab("alive")], undefined, {
      onError,
      ownerSessions: async () => {
        if (answers) return { ...listed("a", "alive"), ended: new Set(["stale"]) };
        if (state === "failed") throw new Error("no list");
        return { ...listed("a"), complete: false };
      },
    });
    void one.loop.start();
    await settle();
    expect(owner.stored().revision).toBe(3);
    expect(idsOf(one.shown.tabs)).toEqual(["a", "alive", "stale"]);
    // Asked more than once by now, and reported once.
    expect(onError.mock.calls).toEqual(state === "failed" ? [[new Error("no list")]] : []);

    answers = true;
    await vi.advanceTimersByTimeAsync(30_000);
    expect(ids(owner.stored())).toEqual(["a", "alive"]);
    expect(idsOf(one.shown.tabs)).toEqual(["a", "alive"]);
    one.loop.stop();
  });

  it("asks again while the first document is unknown, and writes it without an edit", async () => {
    const owner = ownerMock();
    let asked = 0;
    const loop = createLayoutSyncLoop({
      isPaired: true,
      transport: owner.transport(),
      ownerSessions: async () => ({ ...listed("a"), complete: ++asked >= 3 }),
      canSeed: () => true,
      readLocal: () => [paneTab("a")],
      applyRemote: () => {},
    });
    void loop.start();
    await vi.advanceTimersByTimeAsync(10_000);
    expect(ids(owner.stored())).toEqual(["a"]);
    expect(asked).toBe(3);
    loop.stop();
  });

  it("writes the first document from an incomplete list with only the panes a window shows, and adds the rest later", async () => {
    const owner = ownerMock();
    let complete = false;
    // Neither window hears more than the other: "b" is a row that no window shows.
    const list = listingOf(owner, new Set(["a", "b"]));
    const ownerSessions = async () => ({ ...list(complete), ended: new Set(complete ? ["unlisted"] : []) });
    const placesTabless = () => true;
    const one = windowOn(owner, [paneTab("a"), paneTab("unlisted")], undefined, { ownerSessions, placesTabless });
    const two = windowOn(owner, [], undefined, { ownerSessions, placesTabless });
    void one.loop.start();
    void two.loop.start();
    await settle();
    expect(owner.stored().revision).toBe(0);
    await vi.advanceTimersByTimeAsync(60_000);
    expect(ids(owner.stored())).toEqual(["a"]);
    expect(idsOf(two.shown.tabs)).toEqual(["a"]);
    expect(idsOf(one.shown.tabs)).toEqual(["a", "unlisted"]);

    complete = true;
    await vi.advanceTimersByTimeAsync(60_000);
    expect(owner.stored().tabs.map((tab) => tab.id)).toEqual(["tab-a", "tab:owner-b"]);
    for (const window of [one, two]) expect(window.shown.tabs).toEqual(owner.stored().tabs);
    one.loop.stop();
    two.loop.stop();
  });

  it("gives a phone's pane one tab on every desktop, after a restart too, and none to a supervisor's or an unmarked pane", async () => {
    const owner = ownerMock();
    const running = new Set(["a", "phone", "worker"]);
    const list = listingOf(owner, running, new Set(["worker"]));
    let complete = false;
    const ownerSessions = async () => {
      const listing = list(complete);
      return { ...listing, rows: [...listing.rows, row("older")] };
    };
    const options = { ownerSessions, placesTabless: () => true };
    const before = [windowOn(owner, [paneTab("a")], undefined, options), windowOn(owner, [], undefined, options)];
    for (const window of before) void window.loop.start();
    await vi.advanceTimersByTimeAsync(60_000);
    for (const window of before) window.loop.stop();
    expect(ids(owner.stored())).toEqual(["a"]);

    // Both apps start again and know only what they show; their timers run in step.
    complete = true;
    const after = before.map((window) => windowOn(owner, window.shown.tabs, undefined, options));
    for (const window of after) void window.loop.start();
    await vi.advanceTimersByTimeAsync(15_000);
    expect(ids(owner.stored())).toEqual(["a"]);
    await vi.advanceTimersByTimeAsync(15_000);
    expect(owner.stored().tabs.map((tab) => tab.id)).toEqual(["tab-a", "tab:owner-phone"]);

    running.add("later");
    for (const window of after) window.loop.panesChanged();
    await vi.advanceTimersByTimeAsync(60_000);
    expect(ids(owner.stored())).toEqual(["a", "later", "phone"]);
    for (const window of after) expect(window.shown.tabs).toEqual(owner.stored().tabs);

    // Closed by a person, and running on for a while.
    after[1].edit(after[1].shown.tabs.filter((tab) => tab.id !== "tab:owner-later"));
    await vi.advanceTimersByTimeAsync(5_000);
    for (const window of after) window.loop.stop();
    const again = windowOn(owner, after[0].shown.tabs, undefined, options);
    void again.loop.start();
    await vi.advanceTimersByTimeAsync(120_000);
    expect(ids(owner.stored())).toEqual(["a", "phone"]);
    again.loop.stop();
  });

  it("leaves a new pane to the desktop that opened it, and settles with a client that places none", async () => {
    const owner = ownerMock({ ...emptyDoc(1), tabs: [paneTab("a")] });
    const running = new Set(["a"]);
    const list = listingOf(owner, running);
    const ownerSessions = async () => list(true);
    const one = windowOn(owner, [], undefined, { ownerSessions, placesTabless: () => true });
    const older = windowOn(owner, [], undefined, { ownerSessions });
    void one.loop.start();
    void older.loop.start();
    // Listed just before the check, published by its own desktop during the wait.
    await vi.advanceTimersByTimeAsync(9_000);
    running.add("fresh");
    await vi.advanceTimersByTimeAsync(4_000);
    expect(ids(owner.stored())).toEqual(["a"]);
    older.edit([...older.shown.tabs, paneTab("fresh")]);
    running.add("phone");
    await vi.advanceTimersByTimeAsync(60_000);
    expect(owner.stored().tabs.map((tab) => tab.id)).toEqual(["tab-a", "tab-fresh", "tab:owner-phone"]);

    const settled = owner.stored().revision;
    older.edit(older.shown.tabs.map((tab) => (tab.id === "tab-a" ? { ...tab, label: "renamed" } : tab)));
    await vi.advanceTimersByTimeAsync(120_000);
    expect(owner.stored().revision).toBe(settled + 1);
    for (const window of [one, older]) {
      expect(window.shown.tabs).toEqual(owner.stored().tabs);
      window.loop.stop();
    }
  });

  it.each([["an SSH project", false], ["an owner that places none", true]])("does not look again and again for panes of %s", async (_, isPaired) => {
    const owner = ownerMock({ ...emptyDoc(1), tabs: [paneTab("a")] });
    owner.running.add("a");
    const placesTabless = vi.fn(() => false);
    const window = windowOn(owner, [paneTab("a")], undefined, { isPaired, canSeed: () => false, placesTabless });
    void window.loop.start();
    await settle();
    placesTabless.mockClear();
    await vi.advanceTimersByTimeAsync(600_000);
    expect(placesTabless).not.toHaveBeenCalled();
    window.loop.stop();
  });

  it("writes the first document without a supervisor's pane", async () => {
    const owner = ownerMock();
    const list = listingOf(owner, new Set(["a", "worker"]), new Set(["worker"]));
    const one = windowOn(owner, [], undefined, { ownerSessions: async () => list(true) });
    void one.loop.start();
    await settle();
    expect(ids(owner.stored())).toEqual(["a"]);
    one.loop.stop();
  });

  it.each([["just opened", false], ["opened long ago", true]])(
    "keeps the tab and split of a pane, %s, while its id is not known at the first document",
    async (_, unclaimed) => {
      const owner = ownerMock();
      const list = listingOf(owner, new Set(["a", "fresh"]));
      const ownerSessions = async () => {
        const listing = list(true);
        return { ...listing, rows: listing.rows.map((item) => ({ ...item, unclaimed })) };
      };
      const tabWith = (fresh: string) =>
        paneTab("split", split({ type: "leaf", leafId: "leaf-fresh", backendSessionId: fresh }, pane("a")));
      const window = windowOn(owner, [tabWith("daemon-session:fresh")], undefined, { ownerSessions, placesTabless: () => true });
      void window.loop.start();
      await settle();
      expect(window.shown.tabs.map((tab) => tab.id)).toEqual(["tab-split"]);
      window.edit([tabWith("fresh")]);
      await vi.advanceTimersByTimeAsync(60_000);
      expect(owner.stored().tabs).toEqual([tabWith("fresh")]);
      expect(window.shown.tabs).toEqual([tabWith("fresh")]);
      window.loop.stop();
    },
  );

  it("gives a new pane that no desktop publishes a tab in the first document after the wait", async () => {
    const owner = ownerMock();
    const list = listingOf(owner, new Set(["fresh"]));
    const window = windowOn(owner, [], undefined, { ownerSessions: async () => list(true), placesTabless: () => true });
    void window.loop.start();
    await settle();
    expect(owner.stored().revision).toBe(0);
    await vi.advanceTimersByTimeAsync(30_000);
    expect(owner.stored().tabs.map((tab) => tab.id)).toEqual(["tab:owner-fresh"]);
    expect(window.shown.tabs).toEqual(owner.stored().tabs);
    window.loop.stop();
  });

  it("gives a phone's pane one tab when it is looked for before a saved write is known", async () => {
    const owner = ownerMock({ ...emptyDoc(1), tabs: [paneTab("a")] });
    const running = new Set(["a", "b"]);
    const list = listingOf(owner, running);
    const ownerSessions = async () => {
      const listing = list(true);
      return { ...listing, rows: listing.rows.map((item) => ({ ...item, unclaimed: item.sessionId === "phone" })) };
    };
    const direct = owner.transport();
    let isLosing = false;
    const conflicts: boolean[] = [];
    const transport = {
      get: async (after: number | null) => {
        const doc = await direct.get(after);
        // No read tells the window that its write was saved.
        return isLosing ? new Promise<never>(() => {}) : doc;
      },
      put: async (base: number, tabs: SharedTab[]) => {
        const answer = await direct.put(base, tabs);
        conflicts.push(answer.conflict);
        if (conflicts.length === 1) throw Object.assign(new Error("answer lost"), { code: "TIMEOUT" });
        return answer;
      },
    };
    const window = windowOn(owner, [paneTab("a")], undefined, { transport, ownerSessions, placesTabless: () => true });
    void window.loop.start();
    // The first look finds nothing.
    await vi.advanceTimersByTimeAsync(15_000);
    isLosing = true;
    window.edit([paneTab("a"), paneTab("b")]);
    await vi.advanceTimersByTimeAsync(900);
    expect(conflicts).toEqual([false]);
    running.add("phone");
    window.loop.panesChanged();
    await settle();
    expect(conflicts[1]).toBe(true);
    await vi.advanceTimersByTimeAsync(60_000);
    expect(owner.stored().tabs.map((tab) => tab.id)).toEqual(["tab-a", "tab-b", "tab:owner-phone"]);
    expect(window.shown.tabs).toEqual(owner.stored().tabs);
    window.loop.stop();
  });

  it("places a pane no list could name once, but neither a closed one nor one another window is opening", async () => {
    const owner = ownerMock();
    const running = new Set(["a", "closing", "phone"]);
    let complete = false;
    const list = listingOf(owner, running);
    const ownerSessions = async () => list(complete);
    const placesTabless = () => true;
    const one = windowOn(owner, [paneTab("a"), paneTab("closing")], undefined, { ownerSessions, placesTabless });
    const two = windowOn(owner, [], undefined, { ownerSessions, placesTabless });
    void one.loop.start();
    void two.loop.start();
    await vi.advanceTimersByTimeAsync(20_000);
    expect(ids(owner.stored())).toEqual(["a", "closing"]);

    // The owner has not ended the closed pane yet, so its list still names it.
    one.edit([paneTab("a")]);
    await settle();
    complete = true;
    // The second window is still waiting for the owner's id of a pane it opens.
    running.add("fresh");
    two.edit([...two.shown.tabs, paneTab("fresh", { type: "leaf", leafId: "leaf-fresh", backendSessionId: "daemon-session:fresh" })]);
    await vi.advanceTimersByTimeAsync(60_000);
    expect(ids(owner.stored())).toEqual(["a", "fresh", "phone"]);
    two.edit(two.shown.tabs.map((tab) => (tab.id === "tab-fresh" ? paneTab("fresh") : tab)));
    await settle();
    expect(ids(owner.stored())).toEqual(["a", "fresh", "phone"]);
    expect(owner.stored().tabs.map((tab) => tab.id).sort()).toEqual(["tab-a", "tab-fresh", "tab:owner-phone"]);
    for (const window of [one, two]) expect(window.shown.tabs).toEqual(owner.stored().tabs);

    // Placed once: a later close stays, however long the owner still lists the pane.
    two.edit(two.shown.tabs.filter((tab) => tab.id !== "tab:owner-phone"));
    await vi.advanceTimersByTimeAsync(60_000);
    expect(ids(owner.stored())).toEqual(["a", "fresh"]);
    one.loop.stop();
    two.loop.stop();
  });

  it("asks about a missing pane less and less often however often the layout is edited, and publishes every edit", async () => {
    const owner = ownerMock({ ...emptyDoc(3), tabs: [paneTab("a")] });
    const asked: number[] = [];
    const one = windowOn(owner, [paneTab("a"), paneTab("missing")], undefined, {
      ownerSessions: async (sessions) => {
        if (sessions.has("missing")) asked.push(Date.now());
        return listed("a");
      },
    });
    void one.loop.start();
    for (let edit = 0; edit < 60; edit += 1) {
      await vi.advanceTimersByTimeAsync(1_000);
      one.edit(one.shown.tabs.map((tab) => (tab.id === "tab-a" ? { ...tab, label: `name ${edit}` } : tab)));
      await vi.advanceTimersByTimeAsync(400);
      expect(owner.stored().tabs.map((tab) => tab.label)).toEqual([`name ${edit}`]);
    }
    // After 0, 1, 3, 7, 15, 31 and 61 s.
    expect(asked.length).toBeGreaterThanOrEqual(6);
    expect(asked.length).toBeLessThanOrEqual(8);
    expect(idsOf(one.shown.tabs)).toEqual(["a", "missing"]);
    one.loop.stop();
  });

  it("does not publish a missing pane after another window wrote the same first document", async () => {
    const owner = ownerMock();
    const ownerSessions = async () => listed("a");
    const windows = [1, 2].map(() => windowOn(owner, [paneTab("missing")], undefined, { ownerSessions }));
    for (const window of windows) void window.loop.start();
    await vi.advanceTimersByTimeAsync(60_000);
    expect(ids(owner.stored())).toEqual(["a"]);
    for (const window of windows) {
      expect(idsOf(window.shown.tabs)).toEqual(["a", "missing"]);
      window.loop.stop();
    }
  });

  it("keeps a pane the owner has no trace of and stops asking about it", async () => {
    const owner = ownerMock({ ...emptyDoc(3), tabs: [paneTab("a")] });
    const ownerSessions = vi.fn(async () => ({ ...listed("a"), lost: new Set(["lost"]) }));
    const one = windowOn(owner, [paneTab("a"), paneTab("lost")], undefined, { isPaired: false, ownerSessions });
    void one.loop.start();
    await settle();
    const asked = ownerSessions.mock.calls.length;
    one.edit(one.shown.tabs.map((tab) => ({ ...tab, label: "renamed" })));
    await vi.advanceTimersByTimeAsync(120_000);
    expect(ownerSessions).toHaveBeenCalledTimes(asked);
    expect(idsOf(one.shown.tabs)).toEqual(["a", "lost"]);
    expect(owner.stored().tabs).toEqual([{ ...paneTab("a"), label: "renamed" }]);
    one.loop.stop();
  });

  it("waits as long for a complete list however often the layout is edited", async () => {
    const owner = ownerMock();
    const one = windowOn(owner, [paneTab("a")], undefined, {
      ownerSessions: async () => ({ ...listed("a"), complete: false }),
    });
    void one.loop.start();
    for (let edit = 0; edit < 12; edit += 1) {
      await vi.advanceTimersByTimeAsync(500);
      one.edit([{ ...paneTab("a"), label: `name ${edit}` }]);
    }
    await vi.advanceTimersByTimeAsync(500);
    expect(owner.stored().revision).toBe(0);

    await vi.advanceTimersByTimeAsync(30_000);
    expect(owner.stored().tabs.map((tab) => tab.label)).toEqual(["name 11"]);
    one.loop.stop();
  });

  it("closes a pane a complete list misses only once its end is on record", async () => {
    const owner = ownerMock({ ...emptyDoc(3), tabs: [paneTab("a")] });
    const running = ["a"];
    const ended = new Set(["closed"]);
    const one = windowOn(owner, [paneTab("a"), paneTab("lost"), paneTab("closed")], undefined, {
      ownerSessions: async (asked) => ({ ...listed(...running), ended: new Set([...asked].filter((id) => ended.has(id))) }),
    });
    void one.loop.start();
    await vi.advanceTimersByTimeAsync(60_000);
    expect(idsOf(one.shown.tabs)).toEqual(["a", "lost"]);
    expect(ids(owner.stored())).toEqual(["a"]);

    // The lost pane was resumed as another session.
    running.push("resumed");
    one.edit(one.shown.tabs.map((tab) => (tab.id === "tab-lost" ? { ...paneTab("resumed"), id: tab.id } : tab)));
    await vi.advanceTimersByTimeAsync(60_000);
    expect(ids(owner.stored())).toEqual(["a", "resumed"]);
    one.loop.stop();
  });

  it("writes no first document while the owner's list fails", async () => {
    const owner = ownerMock();
    const one = windowOn(owner, [paneTab("a")], undefined, {
      onError: vi.fn(),
      ownerSessions: async () => { throw new Error("no list"); },
    });
    void one.loop.start();
    await vi.advanceTimersByTimeAsync(120_000);
    expect(owner.stored().revision).toBe(0);
    expect(idsOf(one.shown.tabs)).toEqual(["a"]);
    one.loop.stop();
  });

  it("keeps a plain code or key parameter and strips an OAuth callback's code", () => {
    expect(sharedUrl("https://a.test/?code=42&key=k")).toBe("https://a.test/?code=42&key=k");
    expect(sharedUrl("https://a.test/cb?code=42&state=s&auth_token=x&jwt=y")).toBe("https://a.test/cb?state=s");
  });

  it("does not put a document the owner would refuse", async () => {
    const owner = ownerMock({ ...emptyDoc(1), tabs: [paneTab("a")] });
    const one = windowOn(owner);
    void one.loop.start();
    await settle();
    one.edit(Array.from({ length: 129 }, (_, index) => paneTab(`p${index}`)));
    await settle();
    await settle();
    expect(owner.stored().revision).toBe(1);
    one.loop.stop();
  });

  it("settles three windows adding, closing and moving a pane with every pane once", async () => {
    const owner = ownerMock({ ...emptyDoc(1), tabs: [paneTab("a"), paneTab("b"), paneTab("c")] });
    const windows = [windowOn(owner), windowOn(owner), windowOn(owner)];
    for (const one of windows) void one.loop.start();
    await settle();
    owner.running.delete("c");
    windows[0].edit([paneTab("a"), paneTab("b"), paneTab("c"), paneTab("near")]);
    windows[1].edit([paneTab("a"), paneTab("b")]);
    windows[2].edit([paneTab("a", split(pane("a"), pane("b"))), paneTab("c")]);
    for (let round = 0; round < 4; round += 1) await settle();

    expect(ids(owner.stored())).toEqual(["a", "b", "near"]);
    for (const one of windows) {
      expect(ids({ ...owner.stored(), tabs: one.shown.tabs })).toEqual(["a", "b", "near"]);
      one.loop.stop();
    }
  });

  it("keeps both panes two windows add at once", async () => {
    const owner = ownerMock({ ...emptyDoc(1), tabs: [paneTab("a")] });
    const one = windowOn(owner);
    const two = windowOn(owner);
    void one.loop.start();
    void two.loop.start();
    await settle();
    one.edit([paneTab("a", split(pane("a"), pane("b")))]);
    two.edit([paneTab("a", split(pane("a"), pane("c")))]);
    await settle();
    await settle();

    expect(ids(owner.stored())).toEqual(["a", "b", "c"]);
    expect(ids({ ...owner.stored(), tabs: one.shown.tabs })).toEqual(["a", "b", "c"]);
    expect(ids({ ...owner.stored(), tabs: two.shown.tabs })).toEqual(["a", "b", "c"]);
    const revision = owner.stored().revision;
    await settle();
    expect(owner.stored().revision).toBe(revision);
    one.loop.stop();
    two.loop.stop();
  });

  it("keeps a close by one window and an addition by the other", async () => {
    const owner = ownerMock({ ...emptyDoc(1), tabs: [paneTab("a"), paneTab("b")] });
    const one = windowOn(owner);
    const two = windowOn(owner);
    void one.loop.start();
    void two.loop.start();
    await settle();
    one.edit([paneTab("a")]);
    two.edit([paneTab("a"), paneTab("b"), paneTab("c")]);
    await settle();
    await settle();

    expect(ids(owner.stored())).toEqual(["a", "c"]);
    one.loop.stop();
    two.loop.stop();
  });

  it("sends a tab move made offline on top of a rename and a new tab from another window", async () => {
    const owner = ownerMock({ ...emptyDoc(1), tabs: [paneTab("a"), paneTab("b"), paneTab("c")] });
    let code: string | null = null;
    const one = windowOn(owner, [], () => code);
    const two = windowOn(owner);
    void one.loop.start();
    void two.loop.start();
    await settle();
    code = "HOST_UNAVAILABLE";
    one.edit([paneTab("b"), paneTab("c"), paneTab("a")]);
    two.edit([{ ...paneTab("a"), label: "renamed" }, paneTab("b"), paneTab("c"), paneTab("near")]);
    await settle();
    code = null;
    await settle();
    await settle();

    expect(owner.stored().tabs.map((tab) => tab.label)).toEqual(["b", "c", "renamed", "near"]);
    expect(one.shown.tabs).toEqual(owner.stored().tabs);
    expect(two.shown.tabs).toEqual(owner.stored().tabs);
    one.loop.stop();
    two.loop.stop();
  });

  it.each(["PAIRED_HOST_UNAVAILABLE", "HOST_UNAVAILABLE", "TIMEOUT"])(
    "sends an edit made while the owner answered %s, on top of what moved meanwhile",
    async (code) => {
      const owner = ownerMock({ ...emptyDoc(1), tabs: [paneTab("a")] });
      let down: string | null = null;
      const away = windowOn(owner, [], () => down);
      const near = windowOn(owner);
      void away.loop.start();
      void near.loop.start();
      await settle();
      down = code;
      away.edit([paneTab("a"), paneTab("offline")]);
      await settle();
      near.edit([paneTab("a"), paneTab("near")]);
      await settle();
      down = null;
      await settle();

      expect(ids(owner.stored())).toEqual(["a", "near", "offline"]);
      away.loop.stop();
      near.loop.stop();
    },
  );

  it("stores a browser address without its credentials and leaves the open page alone", () => {
    const url = "https://me:pw@a.test/p?q=1&access_token=abc";
    expect(sharedUrl(url)).toBe("https://a.test/p?q=1");
    expect(sharedUrl("https://a.test")).toBe("https://a.test");
    expect(sharedUrl("https://a.test/#/settings/general")).toBe("https://a.test/#/settings/general");
    expect(sharedUrl("https://a.test/cb#access_token=abc&state=1")).toBe("https://a.test/cb");
    const layout = { ...createLayoutState(), tabs: [{ id: "web", kind: "browser" as const, label: "web", browserId: "b", url }] };
    expect(toSharedLayout(layout, {})[0].content?.url).toBe("https://a.test/p?q=1");
    expect(layout.tabs[0].url).toBe(url);
  });
});

describe("a window that starts with panes against an existing document", () => {
  beforeEach(() => { vi.useFakeTimers(); });
  afterEach(() => { vi.useRealTimers(); });

  it("shows the document before the owner lists its sessions, then drops only what no longer runs", async () => {
    const owner = ownerMock({ ...emptyDoc(3), tabs: [paneTab("a")] });
    const list = deferred<OwnerSessionList>();
    const file: SharedPane = { type: "leaf", leafId: "file", backendSessionId: "", paneKind: "file", fileRelPath: "a.ts" };
    const web: SharedTab = {
      id: "web", kind: "browser", label: "web", pinned: false, paneTree: null, content: { paneKind: "browser", url: "https://a.test/" },
    };
    const one = windowOn(owner, [paneTab("b", split(pane("b"), file)), paneTab("dead"), web], undefined, {
      isPaired: false, ownerSessions: () => list.promise,
    });
    void one.loop.start();
    await vi.advanceTimersByTimeAsync(0);
    expect(one.shown.tabs.map((tab) => tab.id).sort()).toEqual(["tab-a", "tab-b", "tab-dead", "web"]);

    list.resolve({ ...listed("a", "b"), ended: new Set(["dead"]) });
    await vi.advanceTimersByTimeAsync(3_000);
    expect(owner.stored().tabs.map((tab) => tab.id).sort()).toEqual(["tab-a", "tab-b", "web"]);
    expect(owner.stored().tabs.find((tab) => tab.id === "tab-b")).toEqual(paneTab("b", split(pane("b"), file)));
    expect(one.shown.tabs).toEqual(owner.stored().tabs);
    one.loop.stop();
  });

  const webTab: SharedTab = {
    id: "web", kind: "browser", label: "web", pinned: false, paneTree: null, content: { paneKind: "browser", url: "https://a.test/" },
  };
  const filePane: SharedPane = { type: "leaf", leafId: "file", backendSessionId: "", paneKind: "file", fileRelPath: "a.ts" };
  const saved = [paneTab("b", split(pane("b"), filePane)), webTab];

  it.each([["an SSH", false], ["a paired", true]])("keeps a tab and a pane closed elsewhere closed in %s project", async (_kind, isPaired) => {
    const owner = ownerMock({ ...emptyDoc(5), tabs: [paneTab("b")] });
    const one = windowOn(owner, saved, undefined, { isPaired, published: { revision: 4, ids: ["web", "tab-b\u0000file"] } });
    void one.loop.start();
    await vi.advanceTimersByTimeAsync(5_000);
    expect(one.shown.tabs).toEqual([paneTab("b")]);
    expect(owner.stored()).toEqual({ ...emptyDoc(5), tabs: [paneTab("b")] });
    one.loop.stop();
  });

  it.each([
    ["no document ever held", { revision: 4, ids: [] }],
    ["only a later document than this one held", { revision: 9, ids: ["web", "tab-b\u0000file"] }],
  ])("publishes a saved tab and pane that %s", async (_why, published) => {
    const owner = ownerMock({ ...emptyDoc(5), tabs: [paneTab("b")] });
    const one = windowOn(owner, saved, undefined, { isPaired: false, published });
    void one.loop.start();
    await vi.advanceTimersByTimeAsync(5_000);
    expect(owner.stored().tabs).toEqual(saved);
    one.loop.stop();
  });

  const start = [paneTab("a"), paneTab("b"), paneTab("c")];
  const shownIn = (tabId: string, sessionId: string): SharedTab =>
    paneTab(tabId, { type: "leaf", leafId: `leaf-${tabId}`, backendSessionId: sessionId });
  /** A window whose first read of `owner` waits for `answer`. */
  function waitingWindow(owner: ReturnType<typeof ownerMock>, isPaired: boolean, options: Partial<LayoutSyncLoopOptions> = {}, tabs = start) {
    const first = deferred<void>();
    const transport = owner.transport();
    const window = windowOn(owner, tabs, undefined, {
      isPaired, ...options,
      transport: { ...transport, get: async (after) => { await first.promise; return transport.get(after); } },
    });
    void window.loop.start();
    return { ...window, answer: () => first.resolve() };
  }
  const settle = () => vi.advanceTimersByTimeAsync(5_000);

  const edits: [string, SharedTab[]][] = [
    ["a replaced session", [shownIn("a", "near"), paneTab("b"), paneTab("c")]],
    ["a new tab", [...start, paneTab("mine")]],
    ["a closed tab", [paneTab("a"), paneTab("c")]],
    ["a split", [paneTab("a", split(pane("a"), pane("near"))), paneTab("b"), paneTab("c")]],
    ["a rename", [paneTab("a"), { ...paneTab("b"), label: "renamed" }, paneTab("c")]],
    ["a move", [paneTab("c"), paneTab("a"), paneTab("b")]],
  ];
  describe.each([["an SSH", false], ["a paired", true]])("%s project edited before its first document came", (_kind, isPaired) => {
    it.each(edits)("keeps and publishes %s", async (_edit, edited) => {
      for (const isPublishDue of [false, true]) {
        const owner = ownerMock({ ...emptyDoc(4), tabs: start });
        const one = waitingWindow(owner, isPaired);
        one.edit(edited);
        if (isPublishDue) await settle();
        one.answer();
        await settle();
        expect(one.shown.tabs).toEqual(edited);
        expect(owner.stored().tabs).toEqual(edited);
        one.loop.stop();
      }
    });

    it("keeps what another desktop changed since", async () => {
      const theirs = [shownIn("a", "other"), shownIn("b", "mine"), { ...paneTab("c"), label: "theirs" }];
      const owner = ownerMock({ ...emptyDoc(4), tabs: theirs });
      const one = waitingWindow(owner, isPaired);
      one.edit([shownIn("a", "near"), { ...paneTab("c"), label: "ours" }]);
      one.answer();
      await settle();
      // The other desktop's session keeps the pane; the one opened here gets a tab of its own.
      const both = [...theirs, { ...paneTab("near"), id: "tab:owner-near", label: "a",
        paneTree: { type: "leaf", leafId: "pane:owner-near", backendSessionId: "near" } }];
      expect(one.shown.tabs).toEqual(both);
      expect(owner.stored()).toEqual({ ...emptyDoc(5), tabs: both });
      one.loop.stop();
    });

    it("writes nothing for an old layout that nobody edited", async () => {
      const theirs = [paneTab("c"), shownIn("a", "other")];
      const owner = ownerMock({ ...emptyDoc(4), tabs: theirs });
      owner.running.delete("b");
      const one = waitingWindow(owner, isPaired);
      one.answer();
      await settle();
      expect(one.shown.tabs).toEqual(theirs);
      expect(owner.stored()).toEqual({ ...emptyDoc(4), tabs: theirs });
      one.loop.stop();
    });

    it("counts an edit made before the loop began", async () => {
      const owner = ownerMock({ ...emptyDoc(4), tabs: start });
      const edited = [shownIn("a", "near"), paneTab("c")];
      const one = waitingWindow(owner, isPaired, { start }, edited);
      one.answer();
      await settle();
      expect(one.shown.tabs).toEqual(edited);
      expect(owner.stored().tabs).toEqual(edited);
      one.loop.stop();
    });
  });
});

describe("the published content saved with a session", () => {
  const sessionOf = (workspaces: Record<string, object>) =>
    ({ version: 3, timestamp: 0, activeWorkspaceId: "", workspaces }) as unknown as PersistedWorkspaceSession;
  const saved = (session: PersistedWorkspaceSession, workspaceId: string) => withLayoutRecords(session, workspaceId,
    captureLayoutRecords(workspaceId, { worktrees: [], activeWorktreePath: null, sessions: {}, layout: createLayoutState() }));
  const doc: SharedLayout = {
    ...emptyDoc(7),
    tabs: [
      paneTab("t", split(pane("t"), { type: "leaf", leafId: "file", backendSessionId: "", paneKind: "file", fileRelPath: "a.ts" })),
      { id: "web", kind: "browser", label: "web", pinned: false, paneTree: null, content: { paneKind: "browser", url: "https://a.test/" } },
    ],
  };
  const record = { revision: 7, ids: ["tab-t\u0000file", "web"] };

  it("is written with its workspace and read back after a restart", () => {
    notePublished("published-noted", "main", doc);
    const written = JSON.parse(JSON.stringify(saved(sessionOf({ "published-noted": {} }), "published-noted"))) as PersistedWorkspaceSession;
    expect(written.workspaces["published-noted"]).toEqual({ sharedContent: { main: record } });

    recallPublished(sessionOf({ "published-read": written.workspaces["published-noted"] }));
    expect(publishedFor("published-read", "main")).toEqual(record);
  });

  it("leaves a session saved without it, or with a broken one, as it was", () => {
    const old = sessionOf({ "published-old": {}, "published-broken": { sharedContent: { main: { revision: "7" } } } });
    recallPublished(old);
    expect(publishedFor("published-old", "main")).toBeUndefined();
    expect(publishedFor("published-broken", "main")).toBeUndefined();
    expect(saved(saved(old, "published-old"), "published-broken")).toEqual(old);
  });

  it("is left as the file has it for a workspace whose layout was not saved", () => {
    notePublished("published-saved", "main", doc);
    notePublished("published-other", "main", { ...doc, revision: 8 });
    const stored = { "published-saved": {}, "published-other": { sharedContent: { main: record } } };
    expect(saved(sessionOf(stored), "published-saved").workspaces).toEqual({ ...stored, "published-saved": { sharedContent: { main: record } } });
  });
});

describe("a pane edited before the first document came", () => {
  beforeEach(() => { vi.useFakeTimers(); });
  afterEach(() => { vi.useRealTimers(); });

  const leaf = (backendSessionId: string): SharedPane => ({ type: "leaf", leafId: "leaf-p", backendSessionId });
  const tabOf = (tree: SharedPane): SharedTab => ({ id: "tab-p", kind: "terminal", label: "p", pinned: false, paneTree: tree });
  const pendingForm = (id: string) => `ssh-pending:4:host${id}`;
  const documents = [["names the ended session", "ended"], ["names another desktop's live session", "live"], ["lacks the pane", null]] as const;
  const starts = [
    ["no id", () => "", false],
    ["the document's id", (id: string) => id, true],
    ["another form of the document's id", pendingForm, true],
    ["a local proxy id not resolved yet", () => "daemon-session:0", false],
    ["an older id", () => "older", false],
  ] as const;
  const edits = ["nothing", "new shell", "retry", "closed", "split", "moved"] as const;
  const cells = [true, false].flatMap((isPaired) => documents.flatMap(([documentName, named]) =>
    starts.flatMap(([startName, startId, isKnown]) => edits.map((edit) =>
      ({ isPaired, documentName, named, startName, startId, isKnown, edit, kind: isPaired ? "paired" : "SSH" })))));

  /** The sessions of the document afterwards. */
  function expected(named: "ended" | "live" | null, isKnown: boolean, edit: (typeof edits)[number]): string[] {
    const theirs = named ? [named] : [];
    // Another desktop's live session stays unless this window was showing that very session.
    const kept = named === "live" && !isKnown ? theirs : [];
    if (edit === "new shell") return [...kept, "near"];
    if (edit === "closed") return kept;
    if (edit === "split") return [...theirs, "near"];
    // The machine restored the ended session, or the one that runs was attached to.
    if (edit === "retry") return named === "live" ? ["live"] : ["restored"];
    return theirs;
  }

  it.each(cells)("$kind: $edit, started with $startName, document $documentName", async ({ isPaired, named, startId, isKnown, edit }) => {
    const other = paneTab("c");
    const session = named ?? "ended";
    const before = leaf(startId(session));
    const pane = tabOf(before);
    const edited = {
      nothing: [other, pane],
      "new shell": [other, tabOf(leaf("near"))],
      retry: [other, tabOf(leaf(named === "live" ? "live" : "restored"))],
      closed: [other],
      split: [other, tabOf(split(before, { ...leaf("near"), leafId: "leaf-near" } as SharedPane))],
      moved: [pane, other],
    }[edit];
    const opened = edit === "new shell" || edit === "split" ? ["near"] : edit === "retry" && named !== "live" ? ["restored"] : [];
    const running = ["c", "live", ...opened];
    const owner = ownerMock({ ...emptyDoc(4), tabs: named ? [other, tabOf(leaf(named))] : [other] });
    const one = windowOn(owner, edited, undefined, {
      isPaired,
      start: [other, pane],
      ownerSessions: async (asked) => ({
        rows: running.map((id) => ({ ...row(id), ...(id === "restored" ? { recoveredFrom: "ended" } : {}) })),
        complete: isPaired,
        ended: new Set([...asked].filter((id) => !running.includes(id))),
      }),
    });
    void one.loop.start();
    await vi.advanceTimersByTimeAsync(5_000);

    expect(idsOf(owner.stored().tabs)).toEqual(["c", ...expected(named, isKnown, edit)].sort());
    // Every running session has one pane here, a shell opened here among them.
    const shown = idsOf(one.shown.tabs).filter((id) => running.includes(id));
    expect(new Set(shown).size).toBe(shown.length);
    expect(shown).toEqual(expect.arrayContaining(opened));
    if (named && edit === "moved") expect(owner.stored().tabs.map((tab) => tab.id)).toEqual(["tab-p", "tab-c"]);
    one.loop.stop();
  });

  it.each([true, false])("keeps both panes when the owner cannot tell whether the document's session runs (paired: %s)", async (isPaired) => {
    const owner = ownerMock({ ...emptyDoc(4), tabs: [tabOf(leaf("other"))] });
    const one = windowOn(owner, [tabOf(leaf("near"))], undefined, {
      isPaired, start: [tabOf(leaf(""))], ownerSessions: async () => ({ ...listed("near"), complete: false }),
    });
    void one.loop.start();
    await vi.advanceTimersByTimeAsync(5_000);
    expect(idsOf(owner.stored().tabs)).toEqual(["near", "other"]);
    expect(idsOf(one.shown.tabs)).toEqual(["near", "other"]);
    one.loop.stop();
  });
});

describe("random edits by several windows", () => {
  beforeEach(() => { vi.useFakeTimers(); });
  afterEach(() => { vi.useRealTimers(); });

  function mapLeaves(tabs: SharedTab[], change: (leaf: SharedLeaf) => SharedPane | null): SharedTab[] {
    const walk = (node: SharedPane): SharedPane | null => {
      if (node.type === "leaf") return change(node);
      const first = walk(node.first);
      const second = walk(node.second);
      return first && second ? { ...node, first, second } : first ?? second;
    };
    return tabs.flatMap((tab) => {
      const paneTree = tab.paneTree ? walk(tab.paneTree) : null;
      return paneTree ? [{ ...tab, paneTree }] : [];
    });
  }

  /** An owner that restores its sessions under new ids and takes closed ones out of the document. */
  function restartingOwner() {
    let stored = emptyDoc(0);
    let saved = deferred<void>();
    let restarts = 0;
    let running = new Map<string, string | undefined>();
    const replacedBy = new Map<string, string>();
    const closed = new Set<string>();
    const listing: { state: "complete" | "partial" | "failed" } = { state: "complete" };
    const current = (id: string): string => {
      const next = replacedBy.get(id);
      return next === undefined ? id : current(next);
    };
    const save = (tabs: SharedTab[]) => {
      stored = {
        ...emptyDoc(stored.revision + 1),
        tabs: mapLeaves(tabs, (leaf) => {
          const backendSessionId = current(leaf.backendSessionId);
          return closed.has(backendSessionId) ? null : { ...leaf, backendSessionId };
        }),
      };
      saved.resolve();
      saved = deferred<void>();
    };
    return {
      listing,
      current,
      stored: () => stored,
      running: () => [...running.keys()].sort(),
      /** The owner lost its latest revisions' count, as after an older state file. */
      regress: () => {
        stored = { ...stored, revision: 1 };
        saved.resolve();
        saved = deferred<void>();
      },
      open: (id: string) => { running.set(id, undefined); },
      close: (id: string) => {
        closed.add(current(id));
        running.delete(current(id));
        if (ids(stored).includes(current(id))) save(stored.tabs);
      },
      restart: () => {
        restarts += 1;
        running = new Map([...running.keys()].map((id) => {
          const next = `${id.split("~")[0]}~${restarts}`;
          replacedBy.set(id, next);
          return [next, id];
        }));
        if (stored.revision > 0) save(stored.tabs);
      },
      sessions: async (asked: ReadonlySet<string>): Promise<OwnerSessionList> => {
        if (listing.state === "failed") throw new Error("no list");
        const rows = [...running].map(([id, recoveredFrom]) => ({ ...row(id), recoveredFrom }));
        const ended = new Set([...asked].filter((id) => closed.has(current(id))));
        return listing.state === "complete" ? { rows, complete: true, ended } : { rows: rows.slice(1), complete: false, ended };
      },
      get: async (after: number | null) => {
        while (after === stored.revision) await saved.promise;
        return stored;
      },
      put: (base: number, tabs: SharedTab[]) => {
        if (base !== stored.revision) return { layout: stored, conflict: true };
        save(tabs);
        return { layout: stored, conflict: false };
      },
    };
  }

  function clientOf(owner: ReturnType<typeof restartingOwner>, isPaired: boolean) {
    const shown = { tabs: [] as SharedTab[] };
    const link = { online: true, losesAnswer: false };
    // Documents sent with an id that means nothing to the other machines.
    const leaked: SharedTab[][] = [];
    const reach = () => {
      if (!link.online) throw Object.assign(new Error("offline"), { code: "PAIRED_HOST_UNAVAILABLE" });
    };
    const create = (resume?: LayoutSyncMemory) => createLayoutSyncLoop({
      isPaired,
      resume,
      transport: {
        get: async (after) => {
          reach();
          const read = await owner.get(after);
          reach();
          return read;
        },
        put: async (base, tabs) => {
          reach();
          if (JSON.stringify(tabs).includes("daemon-session:")) leaked.push(tabs);
          const answer = owner.put(base, tabs);
          if (link.losesAnswer) {
            link.losesAnswer = false;
            throw Object.assign(new Error("answer lost"), { code: "TIMEOUT" });
          }
          return answer;
        },
      },
      ownerSessions: async (asked) => {
        reach();
        return owner.sessions(asked);
      },
      canSeed: () => true,
      readLocal: () => shown.tabs,
      applyRemote: (doc) => { shown.tabs = doc.tabs; },
    });
    let loop = create();
    let away = false;
    const edit = (tabs: SharedTab[]) => {
      shown.tabs = tabs;
      loop.localChanged();
    };
    return {
      isPaired,
      get loop() { return loop; },
      get away() { return away; },
      /** Shows another worktree, or this one again with a new loop. */
      switchWorktree: () => {
        away = !away;
        if (away) {
          loop.stop();
          return;
        }
        loop = create(loop.memory());
        void loop.start();
      },
      shown,
      link,
      leaked,
      edit,
      /** What the pane watcher does: panes move to the ids the owner restored them as. */
      follow: () => {
        const tabs = mapLeaves(shown.tabs, (leaf) => ({ ...leaf, backendSessionId: owner.current(leaf.backendSessionId) }));
        if (JSON.stringify(tabs) !== JSON.stringify(shown.tabs)) edit(tabs);
      },
    };
  }

  const seeds = Array.from({ length: 25 }, (_, index) => index + 1);
  it.each([2, 3].flatMap((count) => seeds.map((seed) => [count, seed] as const)))(
    "shows every running pane once and no closed one on %i windows (seed %i)",
    async (count, seed) => {
      let state = seed;
      const random = (limit: number) => {
        state = (Math.imul(state, 1_103_515_245) + 12_345) >>> 0;
        return (state >>> 16) % limit;
      };
      const pick = <Item,>(items: readonly Item[]): Item | undefined => items[random(Math.max(items.length, 1))];
      const owner = restartingOwner();
      const clients = Array.from({ length: count }, (_, index) => clientOf(owner, index > 0));
      const files = new Set<string>();
      for (const client of clients) void client.loop.start();
      let made = 0;
      let waiting: { client: (typeof clients)[number]; proxy: string; id: string }[] = [];
      const leavesOf = (tabs: SharedTab[]) => {
        const leaves: SharedLeaf[] = [];
        mapLeaves(tabs, (leaf) => {
          leaves.push(leaf);
          return leaf;
        });
        return leaves;
      };
      const arrive = (entry: (typeof waiting)[number]) => {
        waiting = waiting.filter((other) => other !== entry);
        if (!leavesOf(entry.client.shown.tabs).some((leaf) => leaf.backendSessionId === entry.proxy)) return;
        entry.client.edit(mapLeaves(entry.client.shown.tabs, (leaf) =>
          (leaf.backendSessionId === entry.proxy ? { ...leaf, backendSessionId: owner.current(entry.id) } : leaf)));
      };
      const open = (client: (typeof clients)[number], beside: boolean) => {
        const id = `s${++made}`;
        const proxy = client.isPaired ? `daemon-session:${id}` : id;
        owner.open(id);
        if (client.isPaired) waiting.push({ client, proxy, id });
        const { tabs } = client.shown;
        const target = beside ? pick(tabs) : undefined;
        if (target?.paneTree) {
          const paneTree = split(target.paneTree, { type: "leaf", leafId: `leaf-${id}`, backendSessionId: proxy });
          client.edit(tabs.map((tab) => (tab === target ? { ...tab, paneTree } : tab)));
        } else {
          // Every new tab starts with the same leaf id, as in the app.
          client.edit([...tabs, paneTab(id, { type: "leaf", leafId: "leaf-init", backendSessionId: proxy })]);
        }
      };

      for (let step = 0; step < 40; step += 1) {
        await vi.advanceTimersByTimeAsync(random(700));
        const roll = random(22);
        const client = pick(clients.filter((one) => one.link.online && !one.away));
        if (roll < 2) {
          const one = clients[random(clients.length)];
          one.link.online = !one.link.online;
          if (one.link.online) one.follow();
        } else if (roll === 2) {
          owner.restart();
          for (const one of clients) if (one.link.online) one.follow();
        } else if (roll === 3) {
          owner.listing.state = (["complete", "partial", "failed"] as const)[random(3)];
        } else if (roll === 7) {
          clients[random(count)].switchWorktree();
        } else if (roll < 7) {
          const entry = pick(waiting);
          if (entry) arrive(entry);
        } else if (client) {
          const { tabs } = client.shown;
          const leaf = pick(leavesOf(tabs));
          if (roll < 12 || !leaf) {
            open(client, roll % 2 === 0);
            if (roll === 11) {
              const leafId = `file-${step}`;
              files.add(leafId);
              client.edit([...client.shown.tabs, {
                id: leafId, kind: "terminal", label: leafId, pinned: false,
                paneTree: { type: "leaf", leafId, backendSessionId: "", paneKind: "file", fileRelPath: "a.ts" },
              }]);
            }
          } else if (roll < 14) {
            const entry = waiting.find((other) => other.proxy === leaf.backendSessionId);
            if (leaf.paneKind) files.delete(leaf.leafId);
            else owner.close(entry?.id ?? leaf.backendSessionId);
            waiting = waiting.filter((other) => other !== entry);
            client.edit(mapLeaves(tabs, (other) => (other === leaf ? null : other)));
          } else if (roll < 17 && !leaf.paneKind) {
            const rest = mapLeaves(tabs, (other) => (other === leaf ? null : other));
            const target = pick(rest);
            const moved: SharedLeaf = { ...leaf, leafId: `leaf-moved-${step}` };
            client.edit(target?.paneTree
              ? rest.map((tab) => (tab === target ? { ...tab, paneTree: split(target.paneTree as SharedPane, moved) } : tab))
              : [paneTab(`moved-${step}`, moved)]);
          } else if (roll < 19) {
            const target = pick(tabs);
            client.edit(tabs.map((tab) => (tab === target ? { ...tab, label: `name-${step}` } : tab)));
          } else if (roll >= 20) {
            const target = pick(tabs);
            const rest = tabs.filter((tab) => tab !== target);
            const at = random(tabs.length);
            if (target) client.edit([...rest.slice(0, at), target, ...rest.slice(at)]);
          } else {
            client.link.losesAnswer = true;
          }
        }
      }

      owner.listing.state = "complete";
      for (const client of clients) {
        client.link.online = true;
        client.link.losesAnswer = false;
        if (client.away) client.switchWorktree();
        client.follow();
      }
      for (const entry of waiting) arrive(entry);
      await vi.advanceTimersByTimeAsync(120_000);
      owner.regress();
      open(clients[0], false);
      await vi.advanceTimersByTimeAsync(120_000);
      const renamed = clients[1].shown.tabs[0].id;
      clients[1].edit(clients[1].shown.tabs.map((tab) => (tab.id === renamed ? { ...tab, label: "last name" } : tab)));
      await vi.advanceTimersByTimeAsync(5_000);
      const [first, ...others] = clients[1].shown.tabs;
      clients[1].edit([...others, first]);
      await vi.advanceTimersByTimeAsync(5_000);

      expect(owner.stored().tabs.map((tab) => tab.id)).toEqual([...others, first].map((tab) => tab.id));
      expect(owner.stored().tabs.find((tab) => tab.id === renamed)?.label).toBe("last name");
      expect(ids(owner.stored()).filter(Boolean)).toEqual(owner.running());
      expect(leavesOf(owner.stored().tabs).filter((leaf) => leaf.paneKind).map((leaf) => leaf.leafId).sort()).toEqual([...files].sort());
      for (const client of clients) {
        expect(client.shown.tabs).toEqual(owner.stored().tabs);
        expect(client.leaked).toEqual([]);
        client.loop.stop();
      }
    },
  );
});

describe("a put answer slower than the poll waits", () => {
  it("skips the document, keeps the newer edit and goes on polling", async () => {
    vi.useFakeTimers();
    try {
      const tab = (label: string): SharedTab => ({ id: "t", kind: "terminal", label, pinned: false, paneTree: null });
      let local = [tab("first")];
      const held = deferred<void>();
      const applyRemote = vi.fn();
      // One owner: a put is saved when it arrives, and a read waits until the document differs.
      let stored: SharedLayout = { ...emptyDoc(3), tabs: [tab("first")] };
      let saved = deferred<void>();
      const put = vi.fn(async (base: number, tabs: SharedTab[]) => {
        const layout = { ...emptyDoc(base + 1), tabs };
        stored = layout;
        saved.resolve();
        saved = deferred<void>();
        if (put.mock.calls.length === 1) await held.promise;
        return { layout, conflict: false };
      });
      const get = vi.fn(async (after: number | null) => {
        while (after === stored.revision) await saved.promise;
        return stored;
      });
      const loop = createLayoutSyncLoop({ isPaired: false, transport: { get, put }, readLocal: () => local, applyRemote });
      void loop.start();
      await vi.advanceTimersByTimeAsync(0);
      applyRemote.mockClear();
      local = [tab("second")];
      loop.localChanged();
      const flushed = loop.flush();
      local = [tab("third")];
      loop.localChanged();
      await vi.advanceTimersByTimeAsync(16_000);
      expect(applyRemote).not.toHaveBeenCalled();
      expect(get.mock.calls.length).toBeGreaterThan(2);

      held.resolve();
      await vi.advanceTimersByTimeAsync(1_000);
      await flushed;
      loop.stop();
      expect(applyRemote).not.toHaveBeenCalled();
      expect(put.mock.calls.at(-1)?.[1]).toEqual([tab("third")]);
      expect(stored).toEqual({ ...emptyDoc(5), tabs: [tab("third")] });
    } finally {
      vi.useRealTimers();
    }
  });
});

describe("a read answered before a put and delivered after it", () => {
  it("is not applied as a restarted owner", async () => {
    const tab = (label: string): SharedTab => ({ id: "t", kind: "terminal", label, pinned: false, paneTree: null });
    let local = [tab("first")];
    const late = deferred<SharedLayout>();
    const waiting = deferred<void>();
    const next = deferred<void>();
    const applyRemote = vi.fn();
    let reads = 0;
    const loop = createLayoutSyncLoop({
      isPaired: false,
      transport: {
        get: async () => {
          reads += 1;
          if (reads === 1) return { ...emptyDoc(4), tabs: [tab("first")] };
          if (reads === 2) {
            waiting.resolve();
            return late.promise;
          }
          next.resolve();
          return new Promise<SharedLayout>(() => {});
        },
        put: async (base, tabs) => ({ layout: { ...emptyDoc(base + 1), tabs }, conflict: false }),
      },
      readLocal: () => local,
      applyRemote,
    });
    void loop.start();
    await waiting.promise;
    applyRemote.mockClear();
    local = [tab("second")];
    loop.localChanged();
    await loop.flush();
    late.resolve({ ...emptyDoc(4), tabs: [tab("first")] });
    await next.promise;
    loop.stop();

    expect(applyRemote).not.toHaveBeenCalled();
  });
});

describe("a read sent before the owner lost its documents and delivered after the one begun instead was shown", () => {
  const before = [paneTab("a"), paneTab("b")];
  it.each<[what: string, late: SharedLayout, startId: string | undefined, next: number | null]>([
    ["the lost document", { ...emptyDoc(8), startId: "lost", tabs: before }, "begun", null],
    ["no document", emptyDoc(0), "begun", 3],
    ["the lost document of an owner that names no start", { ...emptyDoc(8), tabs: before }, undefined, null],
  ])("undoes nothing with %s", async (_what, late, startId, next) => {
    vi.useFakeTimers();
    try {
      const begun = (revision: number, tabs: SharedTab[]): SharedLayout => ({ ...emptyDoc(revision), ...(startId ? { startId } : {}), tabs });
      let stored: SharedLayout = { ...emptyDoc(7), ...(startId ? { startId: "lost" } : {}), tabs: before };
      const answer = deferred<SharedLayout>();
      const asked: (number | null)[] = [];
      const one = windowOn(ownerMock(), before, undefined, {
        transport: {
          get: async (after) => {
            asked.push(after);
            if (after === 7) return answer.promise;
            return after === stored.revision ? new Promise<never>(() => {}) : stored;
          },
          put: async (base, tabs, baseStartId) => {
            if (base !== stored.revision || baseStartId !== stored.startId) return { layout: stored, conflict: true };
            stored = begun(base + 1, tabs);
            return { layout: stored, conflict: false };
          },
        },
      });
      void one.loop.start();
      await vi.advanceTimersByTimeAsync(0);
      // The put finds the document that another window began.
      stored = begun(1, before);
      one.edit([...before, paneTab("mine")]);
      await vi.advanceTimersByTimeAsync(1_000);
      one.edit([paneTab("a"), paneTab("mine")]);
      await vi.advanceTimersByTimeAsync(1_000);
      expect(stored).toEqual(begun(3, [paneTab("a"), paneTab("mine")]));
      // Another window closes the other tab before the answer is here.
      stored = begun(4, [paneTab("mine")]);

      answer.resolve(late);
      await vi.advanceTimersByTimeAsync(5_000);
      expect(stored).toEqual(begun(4, [paneTab("mine")]));
      expect(one.shown.tabs).toEqual([paneTab("mine")]);
      expect(asked).toEqual([null, 7, next, 4]);
      one.loop.stop();
    } finally {
      vi.useRealTimers();
    }
  });
});

describe("a read that an answered put overtook", () => {
  beforeEach(() => { vi.useFakeTimers(); });
  afterEach(() => { vi.useRealTimers(); });

  const tabs = [paneTab("a"), paneTab("b")];
  const docOf = (startId: string | undefined, revision: number, more: string): SharedLayout =>
    ({ ...emptyDoc(revision), ...(startId ? { startId } : {}), tabs: [...tabs, web(more)] });

  /**
   * A window that held revision 7 of one start, and while its read was out put revision 3 of the next:
   * `next` is what the owner has by the time that read is answered.
   */
  function overtaken(startId: string | undefined, next: SharedLayout) {
    let stored: SharedLayout = { ...emptyDoc(7), ...(startId ? { startId: "lost" } : {}), tabs };
    const begin = () => { stored = { ...emptyDoc(1), ...(startId ? { startId } : {}), tabs }; };
    const answer = deferred<SharedLayout>();
    const asked: (number | null)[] = [];
    const one = windowOn(ownerMock(), tabs, undefined, {
      transport: {
        get: async (after) => {
          asked.push(after);
          if (asked.length === 2) return answer.promise;
          return after === stored.revision ? new Promise<never>(() => {}) : stored;
        },
        put: async (base, sent, baseStartId) => {
          if (base !== stored.revision || baseStartId !== stored.startId) return { layout: stored, conflict: true };
          stored = { ...stored, revision: base + 1, tabs: sent };
          return { layout: stored, conflict: false };
        },
      },
    });
    const edit = async () => {
      begin();
      for (const more of ["one", "two"]) {
        one.edit([...tabs, web(more)]);
        await one.loop.flush();
      }
      expect(stored).toEqual(docOf(startId, 3, "two"));
    };
    return { one, asked, edit, answer: (late: SharedLayout) => { stored = next; answer.resolve(late); } };
  }

  it.each([["begun"], [undefined]])("shows at once what the owner begins again at just the revision held here (start %s)", async (startId) => {
    const next = startId && "third";
    const { one, asked, edit, answer } = overtaken(startId, docOf(next, 3, "new"));
    void one.loop.start();
    await vi.advanceTimersByTimeAsync(0);
    await edit();
    answer(docOf(next, 2, "late"));
    await vi.advanceTimersByTimeAsync(0);
    expect(idsOf(one.shown.tabs)).toContain("new");
    expect(asked.slice(0, 4)).toEqual([null, 7, null, 3]);
    one.loop.stop();
  });

  it("is read again without a pause, and the next one waits for news", async () => {
    const { one, asked, edit, answer } = overtaken("begun", docOf("begun", 3, "two"));
    void one.loop.start();
    await vi.advanceTimersByTimeAsync(0);
    await edit();
    answer({ ...emptyDoc(8), startId: "lost", tabs });
    await vi.advanceTimersByTimeAsync(0);
    expect(asked).toEqual([null, 7, null, 3]);
    expect(one.shown.tabs).toEqual(docOf("begun", 3, "two").tabs);
    one.loop.stop();
  });

  it("is shown from the answer itself when it goes on from the put", async () => {
    const next = docOf("begun", 4, "three");
    const { one, asked, edit, answer } = overtaken("begun", next);
    void one.loop.start();
    await vi.advanceTimersByTimeAsync(0);
    await edit();
    answer(next);
    await vi.advanceTimersByTimeAsync(0);
    expect(one.shown.tabs).toEqual(next.tabs);
    expect(asked).toEqual([null, 7, 4]);
    one.loop.stop();
  });

  it("is read again within the same pass", async () => {
    const next = docOf("begun", 4, "three");
    const { one, asked, edit, answer } = overtaken("begun", next);
    expect(await pass(one.loop)).toBe("settled");
    const passing = one.loop.syncOnce();
    await vi.advanceTimersByTimeAsync(0);
    await edit();
    answer({ ...emptyDoc(8), startId: "lost", tabs });
    expect(await passing).toBe("settled");
    expect(asked).toEqual([null, null, null]);
    expect(one.shown.tabs).toEqual(next.tabs);
  });
});

describe("a first read delivered after a put was answered", () => {
  it("does not bring back a tab that another desktop closed in between", async () => {
    vi.useFakeTimers();
    try {
      const owner = ownerMock({ ...emptyDoc(5), tabs: [paneTab("a")] });
      const first = deferred<SharedLayout>();
      const asked: (number | null)[] = [];
      const one = windowOn(owner, [paneTab("a")], undefined, {
        isPaired: false,
        transport: {
          ...owner.transport(),
          get: (after) => {
            asked.push(after);
            return asked.length === 1 ? first.promise : new Promise<never>(() => {});
          },
        },
      });
      void one.loop.start();
      one.edit([paneTab("a"), paneTab("mine")]);
      await vi.advanceTimersByTimeAsync(3_000);
      expect(owner.stored()).toEqual({ ...emptyDoc(6), tabs: [paneTab("a"), paneTab("mine")] });

      first.resolve({ ...emptyDoc(4), tabs: [paneTab("a"), paneTab("b")] });
      await vi.advanceTimersByTimeAsync(0);
      expect(one.shown.tabs).toEqual([paneTab("a"), paneTab("mine")]);
      expect(asked).toEqual([null, null]);
      one.loop.stop();
    } finally {
      vi.useRealTimers();
    }
  });
});

describe("a remote document still being applied", () => {
  it("keeps polling after an apply that rejects", async () => {
    const failure = new Error("apply failed");
    const reachedSecond = deferred<void>();
    const onError = vi.fn();
    let reads = 0;
    const loop = createLayoutSyncLoop({
      isPaired: true,
      transport: {
        get: async () => (reads < 2 ? emptyDoc(3 + reads++) : new Promise<SharedLayout>(() => {})),
        put: async (base, tabs) => ({ layout: { ...emptyDoc(base + 1), tabs }, conflict: false }),
      },
      readLocal: () => [],
      applyRemote: async (doc) => {
        if (doc.revision === 3) throw failure;
        reachedSecond.resolve();
      },
      onError,
    });
    void loop.start();
    await reachedSecond.promise;
    loop.stop();

    expect(onError).toHaveBeenCalledWith(failure);
  });

  it("holds this window's put until the document is applied", async () => {
    const tab: SharedTab = { id: "t", kind: "terminal", label: "t", pinned: false, paneTree: null };
    const held = deferred<void>();
    const reached = deferred<void>();
    const put = vi.fn(async (base: number, tabs: SharedTab[]) => ({ layout: { ...emptyDoc(base + 1), tabs }, conflict: false }));
    let reads = 0;
    const loop = createLayoutSyncLoop({
      isPaired: false,
      transport: { get: async () => (reads++ === 0 ? emptyDoc(3) : new Promise<SharedLayout>(() => {})), put },
      readLocal: () => [tab],
      applyRemote: () => {
        reached.resolve();
        return held.promise;
      },
    });
    void loop.start();
    await reached.promise;
    loop.localChanged();
    const flushed = loop.flush();
    await Promise.resolve();
    expect(put).not.toHaveBeenCalled();

    held.resolve();
    await flushed;
    loop.stop();
    expect(put).toHaveBeenCalledTimes(1);
  });
});

/** A browser tab: nothing but the document says whether it is still open. */
const web = (id: string, label = id): SharedTab => ({
  id, kind: "browser", label, pinned: false, paneTree: null, content: { paneKind: "browser", url: `https://${id}.test/` },
});

/** Nothing moves the clock here, so a pass that waits for a timer never ends, and none may be left. */
async function pass(loop: LayoutSyncLoop) {
  const answer = await loop.syncOnce();
  expect(vi.getTimerCount()).toBe(0);
  return answer;
}

const ways = ["a pass", "polling"];
/** Lets `loop` settle in one of the two ways to run it. */
async function settleBy(way: string, loop: LayoutSyncLoop) {
  if (way === "a pass") {
    expect(await pass(loop)).toBe("settled");
  } else {
    void loop.start();
    await vi.advanceTimersByTimeAsync(5_000);
  }
  loop.stop();
}

describe("a single pass over a layout nobody looks at", () => {
  beforeEach(() => { vi.useFakeTimers(); });
  afterEach(() => { vi.useRealTimers(); });

  /** What a loop leaves behind that was in step with revision 1 and then saw the layout edited. */
  async function parked(tabs: SharedTab[], edited = tabs, isPaired = true) {
    const owner = ownerMock({ ...emptyDoc(1), tabs });
    const last = windowOn(owner, tabs, undefined, { isPaired });
    expect(await pass(last.loop)).toBe("settled");
    last.edit(edited);
    last.loop.stop();
    return { owner, memory: last.loop.memory() };
  }
  const unanswered = (code: string) => Object.assign(new Error(code), { code });

  describe.each([["an own", false], ["a paired", true]])("of %s project", (_kind, isPaired) => {
    it("takes in a newer document", async () => {
      const mine = [paneTab("a"), web("w")];
      const theirs = [paneTab("a"), paneTab("b")];
      const { owner, memory } = await parked(mine, mine, isPaired);
      await owner.transport().put(1, theirs);
      const next = windowOn(owner, mine, undefined, { isPaired, resume: memory });

      expect(await pass(next.loop)).toBe("settled");
      expect(next.shown.tabs).toEqual(theirs);
      expect(owner.stored()).toEqual({ ...emptyDoc(2), tabs: theirs });
      expect(next.loop.memory()).toMatchObject({ known: owner.stored(), seen: theirs, unanswered: [], mine: theirs });
    });

    it.each([
      ["a close", "the same document", [paneTab("a")], [], ["a"]],
      ["a close", "a newer document", [paneTab("a")], [paneTab("b")], ["a", "b"]],
      ["a new tab", "the same document", [paneTab("a"), web("w"), web("n")], [], ["a", "n", "w"]],
      ["a new tab", "a newer document", [paneTab("a"), web("w"), web("n")], [paneTab("b")], ["a", "b", "n", "w"]],
    ])("sends %s nobody sent into %s", async (_edit, _document, edited, added, result) => {
      const tabs = [paneTab("a"), web("w")];
      const { owner, memory } = await parked(tabs, edited, isPaired);
      if (added.length > 0) await owner.transport().put(1, [...tabs, ...added]);
      const next = windowOn(owner, edited, undefined, { isPaired, resume: memory });

      expect(await pass(next.loop)).toBe("settled");
      expect(idsOf(next.shown.tabs)).toEqual(result);
      expect(owner.stored().tabs).toEqual(next.shown.tabs);
    });

    it("publishes saved terminals into a document without tabs, but none that ended", async () => {
      const owner = ownerMock(emptyDoc(2));
      const one = windowOn(owner, [paneTab("a"), paneTab("dead")], undefined, { isPaired });

      expect(await pass(one.loop)).toBe("settled");
      expect(owner.stored()).toEqual({ ...emptyDoc(3), tabs: [paneTab("a")] });
      expect(one.shown.tabs).toEqual([paneTab("a")]);
    });

    it.each([["no tab", []], ["only a pane without a session", [paneTab("a", pane(""))]]])(
      "writes no first document for a layout with %s", async (_what, tabs) => {
        const owner = ownerMock();
        owner.running.clear();
        const put = vi.fn(owner.transport().put);
        const one = windowOn(owner, tabs, undefined, { isPaired, transport: { ...owner.transport(), put } });

        expect(await pass(one.loop)).toBe("settled");
        expect(put).not.toHaveBeenCalled();
        expect(one.shown.tabs).toEqual(tabs);
      },
    );

    it("asks once about a pane the owner cannot judge, and the next pass settles it", async () => {
      const owner = ownerMock({ ...emptyDoc(2), tabs: [paneTab("a")] });
      let list: OwnerSessionList = { ...listed("a"), complete: false };
      const ownerSessions = vi.fn(async () => list);
      const one = windowOn(owner, [paneTab("a"), paneTab("b")], undefined, { isPaired, ownerSessions });

      expect(await pass(one.loop)).toBe("unsettled");
      expect(ownerSessions).toHaveBeenCalledTimes(1);
      expect([...one.loop.memory().doubted]).toEqual(["tab-b\u0000leaf-b"]);
      expect(idsOf(one.shown.tabs)).toEqual(["a", "b"]);
      expect(owner.stored().revision).toBe(2);

      list = listed("a", "b");
      expect(await pass(one.loop)).toBe("settled");
      expect(ids(owner.stored())).toEqual(["a", "b"]);
    });
  });

  it.each(["the same loop", "the next loop"])("leaves an edit to %s while the owner is out of reach", async (which) => {
    const { owner, memory } = await parked([paneTab("a"), web("w")], [paneTab("a")]);
    const transport = owner.transport();
    let isReachable = false;
    const get = async (after: number | null) => {
      if (!isReachable) throw unanswered("PAIRED_HOST_UNAVAILABLE");
      return transport.get(after);
    };
    const open = (resume: LayoutSyncMemory) =>
      windowOn(owner, [paneTab("a")], undefined, { resume, transport: { ...transport, get } });
    const one = open(memory);
    expect(await pass(one.loop)).toBe("unsettled");
    expect(one.loop.memory()).toEqual(memory);

    isReachable = true;
    const next = which === "the same loop" ? one : open(one.loop.memory());
    expect(await pass(next.loop)).toBe("settled");
    expect(owner.stored()).toEqual({ ...emptyDoc(2), tabs: [paneTab("a")] });
  });

  it("is unsettled while the owner is out of reach, also with nothing unsent", async () => {
    const owner = ownerMock({ ...emptyDoc(1), tabs: [paneTab("a")] });
    const get = async () => { throw unanswered("PAIRED_HOST_UNAVAILABLE"); };
    const one = windowOn(owner, [paneTab("a")], undefined, { transport: { ...owner.transport(), get } });
    expect(await pass(one.loop)).toBe("unsettled");
  });

  it.each([["the owner saved", true], ["never arrived", false]])("remembers a put without an answer that %s", async (_what, isSaved) => {
    const { owner, memory } = await parked([paneTab("a"), web("w")], [paneTab("a")]);
    const transport = owner.transport();
    const put = vi.fn(async (base: number, tabs: SharedTab[]) => {
      if (isSaved) await transport.put(base, tabs);
      throw unanswered("TIMEOUT");
    });
    const one = windowOn(owner, [paneTab("a")], undefined, { resume: memory, transport: { ...transport, put } });
    expect(await pass(one.loop)).toBe("unsettled");
    expect(put).toHaveBeenCalledTimes(1);
    expect(one.loop.memory().unanswered).toEqual([expect.objectContaining({ revision: 2, mine: [paneTab("a")] })]);

    const next = windowOn(owner, [paneTab("a")], undefined, { resume: one.loop.memory() });
    expect(await pass(next.loop)).toBe("settled");
    expect(owner.stored()).toEqual({ ...emptyDoc(2), tabs: [paneTab("a")] });
  });

  it.each([[4, "settled"], [5, "unsettled"]])("sends an edit over %i documents written in between and ends %s", async (writes, answer) => {
    const { owner, memory } = await parked([web("w")], [web("mine")]);
    const transport = owner.transport();
    let left = writes;
    const put = async (base: number, tabs: SharedTab[]) => {
      if (left > 0) await transport.put(owner.stored().revision, [...owner.stored().tabs, web(`other-${left--}`)]);
      return transport.put(base, tabs);
    };
    const one = windowOn(owner, [web("mine")], undefined, { resume: memory, transport: { ...transport, put } });
    expect(await pass(one.loop)).toBe(answer);
    if (answer === "unsettled") expect(await pass(one.loop)).toBe("settled");

    expect(ids(owner.stored())).toEqual(["mine", ...Array.from({ length: writes }, (_, index) => `other-${index + 1}`)]);
    expect(one.shown.tabs).toEqual(owner.stored().tabs);
  });

  it.each(["before the stop", "in the layout that is shown next", "in the layout that is parked"].flatMap((when) =>
    ["with", "without"].flatMap((waits) => ways.map((way) => [when, waits, way]))))(
    "closes a tab whose put was in flight at a stop when it is closed %s, %s waiting for the answer, by %s", async (when, waits, way) => {
      const { owner, memory } = await parked([paneTab("a")], [paneTab("a"), web("n")]);
      const transport = owner.transport();
      const answer = deferred<void>();
      const one = windowOn(owner, [paneTab("a"), web("n")], undefined, {
        resume: memory,
        transport: { ...transport, put: async (base, tabs) => { const saved = await transport.put(base, tabs); await answer.promise; return saved; } },
      });
      const running = one.loop.syncOnce();
      await vi.advanceTimersByTimeAsync(0);
      expect(ids(owner.stored())).toEqual(["a", "n"]);
      if (when === "before the stop") one.edit([paneTab("a")]);
      one.loop.stop();
      const early = one.loop.memory();
      expect(early).toMatchObject({ known: { revision: 1 }, unanswered: [{ revision: 2 }] });
      answer.resolve();
      expect(await running).toBe("unsettled");
      const late = one.loop.memory();
      expect(late).toMatchObject({ known: owner.stored(), seen: owner.stored().tabs, unanswered: [], mine: early.mine });
      const left = waits === "with" ? late : early;

      // An edit of a parked layout is made in what its loop last read, too.
      const resume = when === "in the layout that is parked" ? { ...left, mine: [paneTab("a")] } : left;
      const next = windowOn(owner, when === "in the layout that is shown next" ? one.shown.tabs : [paneTab("a")], undefined, { resume });
      next.edit([paneTab("a")]);
      await settleBy(way, next.loop);
      expect(owner.stored()).toEqual({ ...emptyDoc(3), tabs: [paneTab("a")] });
      expect(next.shown.tabs).toEqual([paneTab("a")]);
    },
  );

  it("changes nothing with a document read after a stop", async () => {
    const { owner, memory } = await parked([paneTab("a"), web("w")]);
    const late = deferred<SharedLayout>();
    const one = windowOn(owner, [paneTab("a"), web("w")], undefined, {
      resume: memory, transport: { ...owner.transport(), get: () => late.promise },
    });
    const running = one.loop.syncOnce();
    one.loop.stop();
    late.resolve({ ...emptyDoc(2), tabs: [paneTab("a")] });
    expect(await running).toBe("unsettled");
    expect(one.loop.memory()).toEqual(memory);
    expect(one.shown.tabs).toEqual([paneTab("a"), web("w")]);
  });

  it("keeps what is unsent while the layout cannot be read", async () => {
    const { owner, memory } = await parked([paneTab("a"), web("w")], [paneTab("a")]);
    let local: SharedTab[] | null = null;
    const loop = createLayoutSyncLoop({
      isPaired: false, resume: memory, transport: owner.transport(), readLocal: () => local, applyRemote: (doc) => { local = doc.tabs; },
    });
    expect(await pass(loop)).toBe("unsettled");
    expect(loop.memory()).toEqual(memory);

    local = [paneTab("a")];
    expect(await pass(loop)).toBe("settled");
    expect(owner.stored()).toEqual({ ...emptyDoc(2), tabs: [paneTab("a")] });
  });

  it("does at once what a timer was set for, and sets none for an edit after it", async () => {
    const { owner, memory } = await parked([paneTab("a"), web("w")]);
    const one = windowOn(owner, [paneTab("a"), web("w")], undefined, { resume: memory, placesTabless: () => true });
    one.edit([paneTab("a")]);
    one.loop.panesChanged();
    expect(vi.getTimerCount()).toBe(2);
    expect(await pass(one.loop)).toBe("settled");
    expect(ids(owner.stored())).toEqual(["a"]);

    one.edit([paneTab("a"), web("n")]);
    expect(vi.getTimerCount()).toBe(0);
    expect(await pass(one.loop)).toBe("settled");
    expect(ids(owner.stored())).toEqual(["a", "n"]);
  });

  it("is one way to run a loop, and polling the other", async () => {
    const owner = ownerMock(emptyDoc(1));
    const single = windowOn(owner);
    expect(single.loop.syncOnce()).toBe(single.loop.syncOnce());
    expect(await pass(single.loop)).toBe("settled");
    await expect(single.loop.start()).rejects.toThrow("syncOnce");
    const polling = windowOn(owner);
    void polling.loop.start();
    await expect(polling.loop.syncOnce()).rejects.toThrow("syncOnce");
    polling.loop.stop();
  });
});

describe("a loop that stops or fails in the middle of a document", () => {
  beforeEach(() => { vi.useFakeTimers(); });
  afterEach(() => { vi.useRealTimers(); });

  const settle = () => vi.advanceTimersByTimeAsync(5_000);
  const before = [paneTab("a"), web("closed"), web("second"), web("third")];
  /** Another device closed a tab, and the owner restarted the terminal's session. */
  const after = [paneTab("a", { type: "leaf", leafId: "leaf-a", backendSessionId: "a2" }), web("second"), web("third")];

  /** A loop over a layout of its own. An apply waits for `gate` and writes nothing once the layout is gone, as in the app. */
  function layoutOn(owner: ReturnType<typeof ownerMock>, tabs: SharedTab[], isPaired: boolean, resume?: LayoutSyncMemory) {
    const layout = { tabs, isCurrent: true, gate: null as Promise<void> | null, sessions: ["a2"] };
    const onError = vi.fn();
    const put = vi.fn(owner.transport().put);
    const applyRemote = vi.fn(async (doc: SharedLayout) => {
      await layout.gate;
      if (layout.isCurrent) layout.tabs = doc.tabs;
    });
    const loop = createLayoutSyncLoop({
      isPaired, resume, transport: { ...owner.transport(), put }, applyRemote, onError,
      ownerSessions: async () => listed(...layout.sessions),
      canSeed: () => true,
      readLocal: () => (layout.isCurrent ? layout.tabs : null),
    });
    /** The owner's answer to a put names the session it started for the pane. */
    const renames = () => put.mockImplementation((base, sent) =>
      owner.transport().put(base, sent.map((tab) => (tab.id === "tab-a" ? after[0] : tab))));
    const edit = (next: SharedTab[]) => { layout.tabs = next; loop.localChanged(); };
    return { layout, loop, put, applyRemote, onError, renames, edit };
  }

  describe.each([["an own", false], ["a paired", true]])("of %s project", (_kind, isPaired) => {
    it.each(["a stop", "a save"].flatMap((end) => ways.map((way) => [end, way])))(
      "leaves %s a memory from before the document, so that %s brings no closed tab back", async (end, way) => {
        for (const isEdited of [false, true]) {
          const owner = ownerMock({ ...emptyDoc(1), tabs: before });
          const one = layoutOn(owner, before, isPaired);
          void one.loop.start();
          await settle();
          const gate = deferred<void>();
          one.layout.gate = gate.promise;
          one.applyRemote.mockClear();
          // A pane the owner does not list yet: it is doubted once the document is shown.
          const opened = isEdited ? [paneTab("fresh")] : [];
          one.edit([...before, ...opened]);
          await owner.transport().put(1, after);
          await vi.advanceTimersByTimeAsync(0);
          expect(one.applyRemote).toHaveBeenCalledTimes(1);
          const local = isEdited ? [paneTab("a"), web("closed"), web("third", "renamed"), ...opened] : before;
          one.edit(local);

          if (end === "a stop") {
            one.loop.stop();
            one.layout.isCurrent = false;
          }
          const memory = one.loop.memory();
          expect({ ...memory, doubted: [...memory.doubted] })
            .toMatchObject({ known: { revision: 1 }, seen: before, unanswered: [], doubted: [], mine: local });
          one.loop.stop();
          one.layout.isCurrent = false;
          gate.resolve();
          await settle();
          expect(one.loop.memory()).toEqual(memory);
          expect(one.put).not.toHaveBeenCalled();

          const two = layoutOn(owner, local, isPaired, memory);
          two.layout.sessions = ["a2", "fresh"];
          await settleBy(way, two.loop);
          expect(two.layout.tabs).toEqual(isEdited ? [after[0], web("third", "renamed"), ...opened] : after);
          expect(owner.stored()).toEqual({ ...emptyDoc(isEdited ? 3 : 2), tabs: two.layout.tabs });
          expect(two.put).toHaveBeenCalledTimes(isEdited ? 1 : 0);
        }
      },
    );

    const stops = ["before the answer to its put", "while the answer to its put is being shown"]
      .flatMap((when) => ways.map((way) => [when, way]));
    const added = [paneTab("a"), web("second")];
    /** What a loop leaves that sent a new tab and stops around the owner's answer, with `last` as its layout. */
    async function stoppedAround(when: string, last = added) {
      const owner = ownerMock({ ...emptyDoc(1), tabs: [paneTab("a")] });
      const one = layoutOn(owner, [paneTab("a")], isPaired);
      void one.loop.start();
      await settle();
      const answer = deferred<void>();
      const shown = deferred<void>();
      one.layout.gate = shown.promise;
      one.applyRemote.mockClear();
      one.renames();
      const save = one.put.getMockImplementation();
      one.put.mockImplementation(async (base, tabs) => {
        const saved = await save!(base, tabs);
        await answer.promise;
        return saved;
      });
      one.edit(added);
      await settle();
      expect(owner.stored()).toEqual({ ...emptyDoc(2), tabs: [after[0], web("second")] });
      const isShowing = when !== stops[0][0];
      if (isShowing) {
        answer.resolve();
        await vi.advanceTimersByTimeAsync(0);
      }
      one.edit(last);
      one.loop.stop();
      one.layout.isCurrent = false;
      answer.resolve();
      await vi.advanceTimersByTimeAsync(0);
      const memory = one.loop.memory();
      expect(memory).toMatchObject({ known: { ...emptyDoc(2), tabs: added }, seen: added, unanswered: [], mine: last });

      shown.resolve();
      await vi.advanceTimersByTimeAsync(0);
      expect(one.loop.memory()).toEqual(memory);
      expect(one.applyRemote).toHaveBeenCalledTimes(isShowing ? 1 : 0);
      expect(one.put).toHaveBeenCalledTimes(1);
      expect(one.layout.tabs).toEqual(last);
      expect(vi.getTimerCount()).toBe(0);
      return { owner, memory };
    }

    it.each(stops)("counts its put as saved after a stop %s, and %s sends nothing again", async (when, way) => {
      const { owner, memory } = await stoppedAround(when);
      const two = layoutOn(owner, memory.mine, isPaired, memory);
      await settleBy(way, two.loop);
      expect(two.layout.tabs).toEqual([after[0], web("second")]);
      expect(two.put).not.toHaveBeenCalled();
    });

    it.each(stops)("leaves a tab closed that another device closed after a stop %s, by %s", async (when, way) => {
      const { owner, memory } = await stoppedAround(when);
      await owner.transport().put(2, [after[0]]);
      const two = layoutOn(owner, memory.mine, isPaired, memory);
      await settleBy(way, two.loop);
      expect(two.layout.tabs).toEqual([after[0]]);
      expect(owner.stored()).toEqual({ ...emptyDoc(3), tabs: [after[0]] });
    });

    it.each(stops)("sends a name given to a tab just before a stop %s, by %s", async (when, way) => {
      const { owner, memory } = await stoppedAround(when, [paneTab("a"), web("second", "renamed")]);
      const two = layoutOn(owner, memory.mine, isPaired, memory);
      await settleBy(way, two.loop);
      expect(two.layout.tabs).toEqual([after[0], web("second", "renamed")]);
      expect(owner.stored()).toEqual({ ...emptyDoc(3), tabs: two.layout.tabs });
    });

    it.each(["a document from another device", "the answer to its own put"])(
      "tries less and less often to show %s, until an edit or a success", async (which) => {
        const owner = ownerMock({ ...emptyDoc(1), tabs: [paneTab("a")] });
        const one = layoutOn(owner, [paneTab("a")], isPaired);
        void one.loop.start();
        await settle();
        let tries: number[] = [];
        let isBroken = true;
        one.applyRemote.mockImplementation(async (doc) => {
          tries.push(Date.now());
          if (isBroken) throw new Error("apply failed");
          one.layout.tabs = doc.tabs;
        });
        /** When it was tried in the next `ms`, in seconds since the first time. */
        const triesWithin = async (ms: number) => {
          tries = [];
          await vi.advanceTimersByTimeAsync(ms);
          return tries.map((at) => (at - tries[0]) / 1_000);
        };
        one.renames();
        if (which === "the answer to its own put") one.edit(added);
        else await owner.transport().put(1, [after[0], web("second")]);
        expect(await triesWithin(100_000)).toEqual([0, 1, 3, 7, 15, 31, 61, 91]);

        one.edit([...one.layout.tabs, web("third")]);
        expect(await triesWithin(10_000)).toEqual([0, 1, 3, 7]);
        expect(one.onError).toHaveBeenCalledTimes(1);

        isBroken = false;
        await vi.advanceTimersByTimeAsync(30_000);
        expect(idsOf(one.layout.tabs)).toEqual(["a2", "second", "third"]);
        expect(owner.stored().tabs).toEqual(one.layout.tabs);

        isBroken = true;
        await owner.transport().put(owner.stored().revision, [after[0]]);
        expect(await triesWithin(5_000)).toEqual([0, 1, 3]);
        expect(one.onError).toHaveBeenCalledTimes(2);
        one.loop.stop();
      },
    );

    it("shows the owner's answer to its put although a read began while showing it hung and then failed", async () => {
      const owner = ownerMock({ ...emptyDoc(1), tabs: [paneTab("a")] });
      const one = layoutOn(owner, [paneTab("a")], isPaired);
      void one.loop.start();
      await settle();
      const hangs = deferred<void>();
      one.renames();
      one.applyRemote.mockImplementationOnce(async () => {
        await hangs.promise;
        throw new Error("apply failed");
      });
      one.edit(added);
      await vi.advanceTimersByTimeAsync(20_000);
      hangs.resolve();
      await settle();
      one.loop.stop();
      expect(one.layout.tabs).toEqual([after[0], web("second")]);
      expect(one.put).toHaveBeenCalledTimes(1);
    });

    it.each(ways)("shows a document again whose apply failed, and %s brings no closed tab back", async (way) => {
      const owner = ownerMock({ ...emptyDoc(1), tabs: before });
      const first = layoutOn(owner, before, isPaired);
      await settleBy(way, first.loop);
      await owner.transport().put(1, after);
      const one = layoutOn(owner, before, isPaired, first.loop.memory());
      one.applyRemote.mockRejectedValueOnce(new Error("apply failed"));
      if (way === "a pass") {
        expect(await pass(one.loop)).toBe("unsettled");
        expect(one.loop.memory()).toEqual(first.loop.memory());
      }
      await settleBy(way, one.loop);
      expect(one.layout.tabs).toEqual(after);
      expect(owner.stored()).toEqual({ ...emptyDoc(2), tabs: after });
    });
  });

  it.each(ways)("counts an earlier put as saved that is in the way of the one in flight at a stop, by %s", async (way) => {
    const owner = ownerMock({ ...emptyDoc(1), tabs: [web("w")] });
    const transport = owner.transport();
    const answer = deferred<void>();
    let reads = 0;
    const put = vi.fn(async (base: number, tabs: SharedTab[]) => {
      const saved = await transport.put(base, tabs);
      if (put.mock.calls.length === 1) throw Object.assign(new Error("answer lost"), { code: "TIMEOUT" });
      await answer.promise;
      return saved;
    });
    const one = windowOn(owner, [web("w")], undefined, {
      transport: { put, get: async (after) => (reads++ === 0 ? transport.get(after) : new Promise<never>(() => {})) },
    });
    void one.loop.start();
    await settle();
    one.edit([web("w"), web("n")]);
    await vi.advanceTimersByTimeAsync(300);
    one.edit([web("w"), web("n"), web("m")]);
    await vi.advanceTimersByTimeAsync(300);
    expect(put).toHaveBeenCalledTimes(2);
    one.loop.stop();
    answer.resolve();
    await vi.advanceTimersByTimeAsync(0);
    const memory = one.loop.memory();
    expect(memory).toMatchObject({ known: owner.stored(), seen: [web("w"), web("n")], unanswered: [], mine: one.shown.tabs });

    await transport.put(2, [web("w")]);
    const two = windowOn(owner, one.shown.tabs, undefined, { resume: memory });
    await settleBy(way, two.loop);
    expect(two.shown.tabs).toEqual([web("w"), web("m")]);
    expect(owner.stored().tabs).toEqual(two.shown.tabs);
  });

  it.each(ways)("keeps what is unsent when another device's document is in the way of a put in flight at a stop, by %s", async (way) => {
    const owner = ownerMock({ ...emptyDoc(1), tabs: [web("w"), web("closed")] });
    const one = layoutOn(owner, [web("w"), web("closed")], true);
    void one.loop.start();
    await settle();
    const answer = deferred<void>();
    one.put.mockImplementation(async (base, tabs) => {
      await owner.transport().put(1, [web("w")]);
      const refused = await owner.transport().put(base, tabs);
      await answer.promise;
      return refused;
    });
    one.edit([web("w"), web("closed"), web("n")]);
    await settle();
    one.loop.stop();
    const before = one.loop.memory();
    answer.resolve();
    await vi.advanceTimersByTimeAsync(0);
    expect(one.loop.memory()).toEqual(before);
    expect(one.layout.tabs).toEqual(before.mine);

    const two = layoutOn(owner, before.mine, true, before);
    await settleBy(way, two.loop);
    expect(two.layout.tabs).toEqual([web("w"), web("n")]);
    expect(owner.stored().tabs).toEqual(two.layout.tabs);
  });

  it("keeps a tab whose put was never answered, although another device closed it", async () => {
    const owner = ownerMock({ ...emptyDoc(1), tabs: [web("w")] });
    const one = layoutOn(owner, [web("w")], true);
    void one.loop.start();
    await settle();
    one.put.mockImplementation(async (base, tabs) => {
      await owner.transport().put(base, tabs);
      return new Promise<never>(() => {});
    });
    one.edit([web("w"), web("n")]);
    await settle();
    one.loop.stop();
    const isAnswered = settledWithin(one.loop.settled(), 20_000);
    await vi.advanceTimersByTimeAsync(20_000);
    expect(await isAnswered).toBe(false);

    await owner.transport().put(2, [web("w")]);
    const two = layoutOn(owner, one.layout.tabs, true, one.loop.memory());
    await settleBy("a pass", two.loop);
    expect(owner.stored().tabs).toEqual([web("w"), web("n")]);
  });

  it("notes no document after a stop, so a late answer brings back no tab that was closed elsewhere", async () => {
    const owner = ownerMock({ ...emptyDoc(1), tabs: [web("w")] });
    const transport = owner.transport();
    const onDocument = (doc: SharedLayout) => notePublished("late-answer", "main", doc);
    const answer = deferred<void>();
    const one = windowOn(owner, [web("w")], undefined, {
      onDocument,
      transport: {
        ...transport,
        put: async (base, tabs) => {
          const saved = await transport.put(base, tabs);
          await answer.promise;
          return saved;
        },
      },
    });
    void one.loop.start();
    await settle();
    one.edit([web("w"), web("n")]);
    await settle();
    one.loop.stop();

    const two = windowOn(owner, one.shown.tabs, undefined, { onDocument, resume: one.loop.memory() });
    void two.loop.start();
    await settle();
    await transport.put(2, [web("w"), web("n"), web("m")]);
    await settle();
    answer.resolve();
    await one.loop.settled();
    two.loop.stop();
    const published = publishedFor("late-answer", "main");
    expect(published).toEqual({ revision: 3, ids: ["w", "n", "m"] });

    // The app starts again with only the saved layout and the note, after another device closed the tab.
    await transport.put(3, [web("w"), web("n")]);
    const three = windowOn(owner, two.shown.tabs, undefined, { published });
    await settleBy("polling", three.loop);
    expect(owner.stored().tabs).toEqual([web("w"), web("n")]);
  });

  it.each([["accepts", true], ["refuses", false]])("says when no put is in flight, also after a stop, and the owner %s it", async (_what, isAccepted) => {
    const owner = ownerMock({ ...emptyDoc(1), tabs: [web("w")] });
    const one = layoutOn(owner, [web("w")], true);
    await one.loop.settled();
    void one.loop.start();
    await settle();
    const answer = deferred<void>();
    one.put.mockImplementation(async (base, tabs) => {
      await answer.promise;
      if (!isAccepted) throw new Error("refused");
      return owner.transport().put(base, tabs);
    });
    one.edit([web("w"), web("n")]);
    await vi.advanceTimersByTimeAsync(300);
    const onSettled = vi.fn();
    const settled = one.loop.settled().then(onSettled);
    one.loop.stop();
    await settle();
    expect(onSettled).not.toHaveBeenCalled();
    answer.resolve();
    await settled;
    expect(one.loop.memory()).toMatchObject(isAccepted ? { known: owner.stored(), unanswered: [] } : { known: { revision: 1 }, unanswered: [{ revision: 2 }] });
  });

  it("goes on asking about a pane when showing the last answer about another one failed", async () => {
    const owner = ownerMock({ ...emptyDoc(1), tabs: [paneTab("a")] });
    let local = [paneTab("a"), paneTab("b"), paneTab("closed")];
    const answers: OwnerSessionList[] = [
      { ...listed("a"), complete: false },
      { ...listed("a"), complete: false, ended: new Set(["closed"]) },
      { ...listed("a", "b"), complete: false, ended: new Set(["closed"]) },
    ];
    let asked = 0;
    let failures = 0;
    const loop = createLayoutSyncLoop({
      isPaired: false, transport: owner.transport(), readLocal: () => local,
      ownerSessions: async () => answers[Math.min(asked++, answers.length - 1)],
      applyRemote: (doc) => {
        if (doc.tabs.length === 2 && failures++ === 0) throw new Error("apply failed");
        local = doc.tabs;
      },
    });
    void loop.start();
    await vi.advanceTimersByTimeAsync(60_000);
    loop.stop();
    expect(failures).toBeGreaterThan(0);
    expect(ids(owner.stored())).toEqual(["a", "b"]);
    expect(local).toEqual(owner.stored().tabs);
  });

  it("goes on asking about a pane after the owner refused an edit", async () => {
    const owner = ownerMock({ ...emptyDoc(1), tabs: [paneTab("a")] });
    const put = vi.fn(owner.transport().put);
    for (let time = 0; time < 3; time += 1) put.mockRejectedValueOnce(new Error("refused"));
    let asked = 0;
    const one = windowOn(owner, [paneTab("a"), paneTab("b"), web("n")], undefined, {
      isPaired: false, transport: { ...owner.transport(), put },
      ownerSessions: async () => (asked++ < 3 ? { ...listed("a"), complete: false } : listed("a", "b")),
    });
    void one.loop.start();
    await vi.advanceTimersByTimeAsync(60_000);
    one.loop.stop();
    expect(ids(owner.stored())).toEqual(["a", "b", "n"]);
    expect(put).toHaveBeenCalledTimes(4);
  });

  const refusal = (code?: string) => Object.assign(new Error("refused"), code ? { code } : {});

  it("sends an edit again that its owner had no room for yet", async () => {
    const owner = ownerMock({ ...emptyDoc(1), tabs: [web("w")] });
    const one = layoutOn(owner, [web("w")], false);
    void one.loop.start();
    await settle();
    one.put.mockRejectedValueOnce(refusal("RATE_LIMITED"));
    one.edit([web("w"), web("n")]);
    await vi.advanceTimersByTimeAsync(10_000);
    one.loop.stop();
    expect(owner.stored()).toEqual({ ...emptyDoc(2), tabs: [web("w"), web("n")] });
  });

  it.each(["INTERNAL_ERROR", "OPERATION_OUTCOME_UNKNOWN", "IO_ERROR"])(
    "sends an edit less and less often that fails with %s, until another edit or a success", async (code) => {
      const owner = ownerMock({ ...emptyDoc(1), tabs: [web("w")] });
      const one = layoutOn(owner, [web("w")], false);
      void one.loop.start();
      await settle();
      let tries: number[] = [];
      let isBroken = true;
      const save = one.put.getMockImplementation()!;
      one.put.mockImplementation(async (base, tabs) => {
        tries.push(Date.now());
        if (isBroken) throw refusal(code);
        return save(base, tabs);
      });
      /** When it was sent in the next `ms`, in seconds since the first time. */
      const triesWithin = async (ms: number) => {
        tries = [];
        await vi.advanceTimersByTimeAsync(ms);
        return tries.map((at) => (at - tries[0]) / 1_000);
      };
      one.edit([web("w"), web("n")]);
      expect(await triesWithin(100_000)).toEqual([0, 1, 3, 7, 15, 31, 61, 91]);
      one.edit([web("w"), web("n"), web("m")]);
      expect(await triesWithin(10_000)).toEqual([0, 1, 3, 7]);
      expect(one.onError).toHaveBeenCalledTimes(1);

      // The layout changes while the one that succeeds is out, so the next put follows without a new edit.
      one.put.mockImplementationOnce(async (base, tabs) => {
        tries.push(Date.now());
        one.layout.tabs = [web("w")];
        return save(base, tabs);
      });
      expect(await triesWithin(22_000)).toEqual([0, 0, 1, 3, 7, 15]);
      expect(owner.stored()).toEqual({ ...emptyDoc(2), tabs: [web("w"), web("n"), web("m")] });

      isBroken = false;
      expect(await triesWithin(30_000)).toEqual([0]);
      expect(owner.stored()).toEqual({ ...emptyDoc(3), tabs: [web("w")] });
      one.loop.stop();
      expect(vi.getTimerCount()).toBe(0);
    },
  );

  it.each(["PAYLOAD_TOO_LARGE", "UNAUTHORIZED", "INVALID_REQUEST", undefined])(
    "sends an edit once that the owner refused with %s, and the next one with it", async (code) => {
      const owner = ownerMock({ ...emptyDoc(1), tabs: [web("w")] });
      const one = layoutOn(owner, [web("w")], false);
      void one.loop.start();
      await settle();
      one.put.mockRejectedValueOnce(refusal(code));
      one.edit([web("w"), web("n")]);
      await vi.advanceTimersByTimeAsync(600_000);
      expect(one.put).toHaveBeenCalledTimes(1);
      one.edit([web("w"), web("n"), web("m")]);
      await settle();
      one.loop.stop();
      expect(one.put).toHaveBeenCalledTimes(2);
      expect(owner.stored().tabs).toEqual([web("w"), web("n"), web("m")]);
    },
  );

  it("counts an edit made while the document waited as read, also when the answer leaves it out", async () => {
    const owner = ownerMock({ ...emptyDoc(1), tabs: before });
    let local = before;
    const loop = createLayoutSyncLoop({
      isPaired: false, transport: owner.transport(), readLocal: () => local,
      // The app puts the edits made meanwhile on top and answers with the document alone.
      applyRemote: (doc) => {
        if (doc.revision === 2) local = [after[0], web("third")];
        return doc.tabs;
      },
    });
    expect(await pass(loop)).toBe("settled");
    await owner.transport().put(1, after);
    expect(await pass(loop)).toBe("settled");
    loop.stop();
    expect(loop.memory()).toMatchObject({ known: { revision: 2 }, seen: after, mine: local });

    const next = layoutOn(owner, local, false, loop.memory());
    await settleBy("a pass", next.loop);
    expect(owner.stored()).toEqual({ ...emptyDoc(3), tabs: local });
  });
});

describe("standalone tabs", () => {
  const fileTab: WorkspaceTab = {
    kind: "file", id: "file", label: "main.rs", path: "/repo/src/main.rs", backendSessionId: "backend-1",
    line: null, col: null, workspaceId: "ws", previewId: "file",
  };
  const browserTab: WorkspaceTab = {
    kind: "browser", id: "web", label: "Docs", browserId: "b1", url: "https://example.com/docs",
  };
  /** What window A publishes, as another window receives it. */
  const published = (tabs: WorkspaceTab[]): SharedLayout => decodeSharedLayout(JSON.parse(JSON.stringify({
    workspaceId: "ws",
    revision: 1,
    tabs: toSharedLayout(createLayoutState(tabs, tabs[0].id), { s1: session("s1", "backend-1") }, undefined, "/repo"),
  })));

  it("publishes a workspace-relative file path and shows both tabs on another window", () => {
    const doc = published([fileTab, browserTab]);
    expect(doc.tabs.map((tab) => tab.content)).toEqual([
      { paneKind: "file", fileRelPath: "src/main.rs" },
      { paneKind: "browser", url: "https://example.com/docs" },
    ]);

    const { layout } = applySharedLayout(createLayoutState(), doc, () => null, { workspaceRoot: "/repo", workspaceId: "ws" });

    expect(layout.tabs).toMatchObject([
      { kind: "file", id: "file", path: "/repo/src/main.rs", previewId: "file" },
      { kind: "browser", id: "web", url: "https://example.com/docs" },
    ]);
    expect(toSharedLayout(layout, {}, undefined, "/repo")).toEqual(doc.tabs);
  });

  it("fetches a file tab of a paired workspace from its host", () => {
    const { layout } = applySharedLayout(createLayoutState(), published([fileTab]), () => null, {
      workspaceRoot: "/repo", workspaceId: "daemon:host:ws",
    });
    expect(layout.tabs[0]).toMatchObject({
      kind: "file", remote: { workspaceId: "daemon:host:ws", path: "/repo/src/main.rs", sessionId: null },
    });
    expect(toSharedLayout(layout, {}, undefined, "/repo")[0].content).toEqual({ paneKind: "file", fileRelPath: "src/main.rs" });
  });

  it("publishes an unknown kind back unchanged and in place after this window splits a pane", () => {
    const unknown: SharedTab = {
      id: "board", kind: "whiteboard", label: "Board", pinned: false, paneTree: null,
      content: { paneKind: "whiteboard", hostId: "h1" },
    };
    const [terminal] = published([terminalTab("tab", "s1")]).tabs;
    const doc = decodeSharedLayout({ workspaceId: "ws", revision: 2, tabs: [unknown, terminal] });
    const { layout } = applySharedLayout(createLayoutState(), doc, () => "s1");
    const unshown = unshownSharedTabs(doc, layout);
    const split = layoutReducer(layout, { type: "SPLIT_PANE", tabId: "tab", direction: "horizontal", sessionId: "s2" });

    const republished = withUnshownTabs(
      toSharedLayout(split, { s1: session("s1", "backend-1"), s2: session("s2", "backend-2") }),
      unshown,
    );

    expect(republished.map((tab) => tab.id)).toEqual(["board", "tab"]);
    expect(republished[0]).toEqual(unknown);
  });

  it("leaves out content the host would refuse the whole put for", () => {
    const tabs: WorkspaceTab[] = [
      { ...browserTab, url: "https://example.com/\u0007" },
      { kind: "remoteDesktop", id: "rd", label: "Desk", hostId: "h".repeat(513), sessionId: "" },
    ];
    const shared = toSharedLayout(createLayoutState(tabs, "web"), {}, undefined, "/repo");
    expect(shared.map((tab) => tab.content)).toEqual([undefined, undefined]);
  });

  it("refuses an absolute content path and never publishes one or a file URL", () => {
    expect(() => decodeSharedLayout({
      workspaceId: "ws",
      revision: 1,
      tabs: [{
        id: "f", kind: "file", label: "f", pinned: false, paneTree: null,
        content: { paneKind: "file", fileRelPath: "/etc/passwd" },
      }],
    })).toThrow(/INVALID_SHARED_LAYOUT:tab.content.fileRelPath/);
    const outside = toSharedLayout(
      createLayoutState([{ ...fileTab, path: "/etc/passwd" }, { ...browserTab, url: "file:///etc/passwd" }], "file"),
      {}, undefined, "/repo",
    );
    expect(outside.map((tab) => tab.content)).toEqual([undefined, undefined]);
  });
});

describe("legacy layoutSyncV1 documents", () => {
  const legacy: SharedLayout = {
    workspaceId: "ws",
    revision: 3,
    tabs: [{
      id: "tab", kind: "terminal", label: "tab", pinned: false,
      paneTree: { type: "leaf", leafId: "leaf-a", backendSessionId: "backend-1" },
    }],
  };

  it("decodes a document with no worktreeKey and no pane metadata", () => {
    const decoded = decodeSharedLayout(JSON.parse(JSON.stringify(legacy)));
    expect(decoded).toEqual(legacy);
    expect(decoded.worktreeKey).toBeUndefined();
  });

  it("applies it without inventing metadata", () => {
    const { layout } = applySharedLayout(createLayoutState(), decodeSharedLayout(legacy), () => "s1");
    expect(layout.layoutsByTabId.tab.contentsByLeafId).toMatchObject({ "leaf-a": { kind: "terminal", sessionId: "s1" } });
    expect(firstTerminalTab(layout).sessionId).toBe("s1");
  });

  it("rejects a worktreeKey or leaf kind the host would refuse", () => {
    expect(() => decodeSharedLayout({ ...legacy, worktreeKey: "/Users/alice/repo" }))
      .toThrow(/INVALID_SHARED_LAYOUT:layout.worktreeKey/);
    expect(() => decodeSharedLayout({
      ...legacy,
      tabs: [{ ...legacy.tabs[0], paneTree: { type: "leaf", leafId: "l", backendSessionId: "", paneKind: "video" } }],
    })).toThrow(/INVALID_SHARED_LAYOUT:pane.paneKind/);
    expect(() => decodeSharedLayout({
      ...legacy,
      tabs: [{
        ...legacy.tabs[0],
        paneTree: { type: "leaf", leafId: "l", backendSessionId: "", paneKind: "file", fileRelPath: "/etc/passwd" },
      }],
    })).toThrow(/INVALID_SHARED_LAYOUT:pane.fileRelPath/);
  });
});

describe("terminal leaf conversation identity", () => {
  const conversation = { key: "session_id" as const, id: "conv-1" };

  function agentSession(id: string, backendSessionId: string | null, extra: Partial<TerminalSession> = {}): TerminalSession {
    return { ...session(id, backendSessionId ?? ""), backendSessionId, agentType: "claude", providerSession: conversation, ...extra };
  }

  function agentDoc(...leaves: Array<{ leafId: string; backendSessionId: string }>): SharedLayout {
    const leaf = (entry: { leafId: string; backendSessionId: string }) => ({
      type: "leaf" as const, ...entry, agentType: "claude", providerSession: conversation,
    });
    return {
      workspaceId: "ws",
      revision: 4,
      tabs: [{
        id: "tab", kind: "terminal", label: "tab", pinned: false,
        paneTree: leaves.length === 1
          ? leaf(leaves[0])
          : { type: "split", direction: "horizontal", ratio: 0.5, first: leaf(leaves[0]), second: leaf(leaves[1]) },
      }],
    };
  }

  it("publishes agentType and the provider key/id only, and round-trips them through the decoder", () => {
    const layout = createLayoutState([terminalTab("tab", "s1")], "tab");
    const sessions = {
      s1: agentSession("s1", "backend-1", {
        providerSession: { key: "session_id", id: "conv-1", transcriptPath: "/Users/alice/.claude/x.jsonl", launcher: "mhc" },
      }),
    };
    const tabs = toSharedLayout(layout, sessions);
    const leaf = tabs[0].paneTree;
    expect(leaf).toEqual({
      type: "leaf",
      leafId: expect.any(String),
      backendSessionId: "backend-1",
      agentType: "claude",
      providerSession: { key: "session_id", id: "conv-1" },
    });
    const decoded = decodeSharedLayout(JSON.parse(JSON.stringify({ workspaceId: "ws", revision: 1, tabs })));
    expect(decoded.tabs[0].paneTree).toEqual(leaf);
  });

  it("keeps a plain shell leaf, and a legacy leaf, free of identity fields", () => {
    const tabs = toSharedLayout(createLayoutState([terminalTab("tab", "s1")], "tab"), { s1: session("s1", "backend-1") });
    expect(Object.keys(tabs[0].paneTree ?? {}).sort()).toEqual(["backendSessionId", "leafId", "type"]);
    const legacy = decodeSharedLayout({
      workspaceId: "ws", revision: 1,
      tabs: [{ id: "t", kind: "terminal", label: "t", pinned: false, paneTree: { type: "leaf", leafId: "l", backendSessionId: "b" } }],
    });
    expect(legacy.tabs[0].paneTree).toEqual({ type: "leaf", leafId: "l", backendSessionId: "b" });
  });

  it("rejects an identity the host would refuse", () => {
    const withLeaf = (extra: Record<string, unknown>) => ({
      workspaceId: "ws", revision: 1,
      tabs: [{ id: "t", kind: "terminal", label: "t", pinned: false, paneTree: { type: "leaf", leafId: "l", backendSessionId: "b", ...extra } }],
    });
    expect(() => decodeSharedLayout(withLeaf({ providerSession: { key: "path", id: "x" } }))).toThrow(/pane.providerSession.key/);
    expect(() => decodeSharedLayout(withLeaf({ providerSession: { key: "session_id", id: "" } }))).toThrow(/pane.providerSession.id/);
    expect(() => decodeSharedLayout(withLeaf({ providerSession: { key: "session_id", id: "a".repeat(513) } }))).toThrow(/pane.providerSession.id/);
    expect(() => decodeSharedLayout(withLeaf({ agentType: "a".repeat(65) }))).toThrow(/pane.agentType/);
  });

  it("reuses the local session holding the conversation when the leaf's backend is unknown", () => {
    // The helper restarted: the conversation now lives under backend-new, the leaf names backend-dead.
    const state = { workspaceId: "ws", layout: createLayoutState(), sessions: { live: agentSession("live", "backend-new") } };
    const { state: next, mintedSessions } = applySharedLayoutToState(state, agentDoc({ leafId: "leaf-a", backendSessionId: "backend-dead" }));
    expect(mintedSessions).toEqual([]);
    expect(next.layout.layoutsByTabId.tab.sessionIdsByLeafId["leaf-a"]).toBe("live");
  });

  it("mints a pane carrying the leaf's conversation when no local session holds it", () => {
    const state = { workspaceId: "ws", layout: createLayoutState(), sessions: {} as Record<string, TerminalSession> };
    const { mintedSessions } = applySharedLayoutToState(state, agentDoc({ leafId: "leaf-a", backendSessionId: "backend-dead" }));
    expect(mintedSessions).toEqual([expect.objectContaining({
      id: "layout-sync:backend-dead",
      backendSessionId: "backend-dead",
      agentType: "claude",
      providerSession: conversation,
    })]);
  });

  it("never binds one session to two leaves naming the same conversation", () => {
    const state = { workspaceId: "ws", layout: createLayoutState(), sessions: { live: agentSession("live", "backend-new") } };
    const { state: next, mintedSessions } = applySharedLayoutToState(state, agentDoc(
      { leafId: "leaf-a", backendSessionId: "backend-dead-1" },
      { leafId: "leaf-b", backendSessionId: "backend-dead-2" },
    ));
    const bound = next.layout.layoutsByTabId.tab.sessionIdsByLeafId;
    expect(bound["leaf-a"]).toBe("live");
    expect(bound["leaf-b"]).toBe("layout-sync:backend-dead-2");
    expect(mintedSessions.map((minted) => minted.id)).toEqual(["layout-sync:backend-dead-2"]);
  });

  it("does not steal a session another leaf resolves to by backend, or one shown under another leaf", () => {
    // leaf-b names backend-new directly, so leaf-a must not also take its session.
    const state = { workspaceId: "ws", layout: createLayoutState(), sessions: { live: agentSession("live", "backend-new") } };
    const viaBackend = applySharedLayoutToState(state, agentDoc(
      { leafId: "leaf-a", backendSessionId: "backend-dead" },
      { leafId: "leaf-b", backendSessionId: "backend-new" },
    ));
    expect(viaBackend.state.layout.layoutsByTabId.tab.sessionIdsByLeafId).toEqual({
      "leaf-a": "layout-sync:backend-dead",
      "leaf-b": "live",
    });

    // The local layout already shows `live` under a different leaf.
    const shown = createLayoutState([terminalTab("other", "live")], "other");
    const elsewhere = applySharedLayoutToState(
      { workspaceId: "ws", layout: shown, sessions: state.sessions },
      agentDoc({ leafId: "leaf-a", backendSessionId: "backend-dead" }),
    );
    expect(elsewhere.state.layout.layoutsByTabId.tab.sessionIdsByLeafId["leaf-a"]).toBe("layout-sync:backend-dead");
  });
});

describe("the panes shown since the last document", () => {
  it("are the newest ones, however many the owner never named", () => {
    let shown: ReturnType<typeof withShown> = [];
    for (let index = 0; index < 300; index += 1) shown = withShown(shown, [], [paneTab(`${index}`)]);
    expect(shown).toHaveLength(256);
    expect([shown[0]![1], shown.at(-1)![1]]).toEqual(["44", "299"]);
  });
});

describe("readAgain", () => {
  const browserTab = (id: string): SharedTab => ({
    id, kind: "browser", label: id, pinned: false, paneTree: null,
    content: { paneKind: "browser", url: `https://${id}.test/` },
  });

  it("never drops an in-flight fresh read so steady 300 ms events with 400 ms reads still show the new tab", async () => {
    vi.useFakeTimers();
    try {
      let stored: SharedLayout = { ...emptyDoc(1), tabs: [browserTab("initial")] };
      let local: SharedTab[] = [];
      const applied: SharedLayout[] = [];
      const loop = createLayoutSyncLoop({
        isPaired: false,
        transport: {
          get: async (after) => {
            if (after === null) {
              return await new Promise<SharedLayout>((resolve) => {
                setTimeout(() => resolve(stored), 400);
              });
            }
            return await new Promise<SharedLayout>(() => {});
          },
          put: async (base, tabs) => ({ layout: { ...emptyDoc(base + 1), tabs }, conflict: false }),
        },
        readLocal: () => local,
        applyRemote: (doc) => {
          local = doc.tabs;
          applied.push(doc);
        },
      });
      void loop.start();
      await vi.advanceTimersByTimeAsync(400);
      expect(applied.at(-1)?.tabs.map((t) => t.id)).toEqual(["initial"]);

      stored = { ...emptyDoc(2), tabs: [browserTab("initial"), browserTab("steady")] };
      // Steady 300 ms events while each fresh read takes 400 ms: the fresh read must finish and show.
      loop.readAgain();
      await vi.advanceTimersByTimeAsync(300);
      loop.readAgain();
      await vi.advanceTimersByTimeAsync(150);
      expect(applied.at(-1)?.tabs.map((t) => t.id)).toEqual(["initial", "steady"]);
      loop.stop();
    } finally {
      vi.useRealTimers();
    }
  });

  it("keeps a restart notice received while adopt() awaits so the next read is fresh", async () => {
    let stored: SharedLayout = { ...emptyDoc(1), startId: "s1", tabs: [browserTab("before")] };
    let local: SharedTab[] = [];
    const adoptStarted = deferred<void>();
    const adoptRelease = deferred<void>();
    const secondRead = deferred<number | null>();
    const showedRestarted = deferred<SharedLayout>();
    let gets = 0;
    let applies = 0;
    const loop = createLayoutSyncLoop({
      isPaired: false,
      transport: {
        get: async (after) => {
          gets += 1;
          if (gets === 2) secondRead.resolve(after);
          if (after === null) return stored;
          return await new Promise<SharedLayout>(() => {});
        },
        put: async (base, tabs) => ({ layout: { ...emptyDoc(base + 1), tabs }, conflict: false }),
      },
      readLocal: () => local,
      applyRemote: async (doc) => {
        applies += 1;
        if (applies === 1) {
          adoptStarted.resolve();
          await adoptRelease.promise;
        }
        local = doc.tabs;
        if (doc.tabs.some((t) => t.id === "restarted")) showedRestarted.resolve(doc);
      },
    });
    void loop.start();
    await adoptStarted.promise;
    // The stream reconnects while adopt() is still awaiting; adopt() finishing must not clear it.
    stored = { ...emptyDoc(1), startId: "s2", tabs: [browserTab("restarted")] };
    loop.readAgain();
    adoptRelease.resolve();
    expect(await secondRead.promise).toBeNull();
    const shown = await showedRestarted.promise;
    expect(shown.startId).toBe("s2");
    expect(shown.tabs.map((t) => t.id)).toEqual(["restarted", "before"]);
    loop.stop();
  });

  it("retries a fresh read after a failed or empty fresh read following readAgain", async () => {
    vi.useFakeTimers();
    try {
      let stored: SharedLayout = { ...emptyDoc(1), startId: "s1", tabs: [browserTab("before")] };
      let local: SharedTab[] = [];
      const afters: Array<number | null> = [];
      const adoptStarted = deferred<void>();
      const adoptRelease = deferred<void>();
      const loop = createLayoutSyncLoop({
        isPaired: false,
        transport: {
          get: async (after) => {
            afters.push(after);
            if (afters.length === 1) return stored;
            if (afters.length === 2) throw new Error("transient");
            if (afters.length === 3) return null;
            return after === null ? stored : await new Promise<SharedLayout>(() => {});
          },
          put: async (base, tabs) => ({ layout: { ...emptyDoc(base + 1), tabs }, conflict: false }),
        },
        readLocal: () => local,
        applyRemote: async (doc) => {
          if (local.length === 0) { adoptStarted.resolve(); await adoptRelease.promise; }
          local = doc.tabs;
        },
      });
      void loop.start();
      await adoptStarted.promise;
      stored = { ...emptyDoc(1), startId: "s2", tabs: [browserTab("restarted")] };
      loop.readAgain();
      adoptRelease.resolve();
      await vi.advanceTimersByTimeAsync(2_000);
      expect(afters.slice(0, 4)).toEqual([null, null, null, null]);
      expect(local.map((t) => t.id)).toEqual(["restarted", "before"]);
      loop.stop();
    } finally {
      vi.useRealTimers();
    }
  });
});

describe("the values a window remembers as replaced", () => {
  beforeEach(() => { vi.useFakeTimers(); });
  afterEach(() => { vi.useRealTimers(); });

  const named = (customLabel: string): SharedTab => ({ ...web("a"), customLabel });
  const memoryOf = (tabs: SharedTab[]): LayoutSyncMemory => ({
    known: { ...emptyDoc(1), tabs }, seen: null, unanswered: [], mine: tabs, doubted: new Set(), named: new Set(),
  });
  /** What the replaced `field` of the tabs was, after the edits that made `edits` of `first`, one by one. */
  const formerly = (field: string, first: SharedTab, ...edits: SharedTab[]) => edits
    .reduce((memory, tab) => withMine(memory, [tab]), memoryOf([first]))
    .replaced?.filter(([, name]) => name === field).map(([, , value]) => value) ?? [];

  it("keeps more than the last former value of a tab", () => {
    expect(formerly("label", web("a", "one"), web("a", "two"), web("a", "three"))).toEqual(["one", "two"]);
  });

  it("does not remember the former titles of a terminal, which nobody gave", () => {
    expect(formerly("label", paneTab("a"), { ...paneTab("a"), label: "vim" })).toEqual([]);
  });

  it("remembers what a put whose answer was lost replaced", () => {
    const sent = [named("new")];
    const memory = { ...memoryOf([named("old")]), unanswered: [{ revision: 2, tabs: canonicalJson(sent), mine: sent }] };
    expect(withAnswer(memory, { ...emptyDoc(2), tabs: sent })?.replaced).toContainEqual(["a", "customLabel", "old"]);
  });

  it("takes a value it replaced for older in the first document it meets after a restart", async () => {
    // An older daemon names no start, so the first document continues the empty one read before it.
    let stored: SharedLayout = { ...emptyDoc(1), tabs: [named("between")] };
    const one = windowOn(ownerMock(), [named("new")], undefined, {
      isPaired: false,
      resume: {
        known: emptyDoc(0), seen: [named("first")], unanswered: [], mine: [named("new")], doubted: new Set(), named: new Set(),
        replaced: [["a", "customLabel", "first"], ["a", "customLabel", "between"]],
      },
      transport: {
        get: async () => stored,
        put: async (base, tabs) => {
          if (base !== stored.revision) return { layout: stored, conflict: true };
          stored = { ...stored, revision: base + 1, tabs };
          return { layout: stored, conflict: false };
        },
      },
    });
    await one.loop.syncOnce();
    expect(stored.tabs).toEqual([named("new")]);
    one.loop.stop();
  });
});
