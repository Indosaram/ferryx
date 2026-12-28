import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import { serializeWorkspaceState } from "../lib/sessionPersistence";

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
} from "../lib/types";
import { createLayoutState, layoutReducer } from "./layout";
import {
  applySharedLayout,
  applySharedLayoutToState,
  createLayoutSyncLoop,
  decodeSharedLayout,
  firstSharedTabs,
  mergeSharedTabs,
  ownerLayoutSessions,
  sharedUrl,
  isValidSharedFileRelPath,
  isValidSharedWorktreeKey,
  publishPersistedLayouts,
  sharedFileRelPath,
  toRevision,
  toSharedLayout,
  unshownSharedTabs,
  wireWorktreeKey,
  withUnshownTabs,
  type SharedLayout,
  type SharedPane,
  type SharedTab,
} from "./layoutSync";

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

  it("seeds only inactive local workspaces the daemon holds at revision 0", async () => {
    const puts: Array<{ workspaceId: string; baseRevision: number; tabs: SharedTab[] }> = [];
    const revisions: Record<string, number> = { idle: 0, newer: 3, active: 0, paired: 0 };
    const transportFor = (workspaceId: string) => ({
      get: async () => ({ ...emptyDoc(revisions[workspaceId]), workspaceId }),
      put: async (baseRevision: number, tabs: SharedTab[]) => {
        puts.push({ workspaceId, baseRevision, tabs });
        return { layout: { workspaceId, revision: baseRevision + 1, tabs }, conflict: false };
      },
    });
    const layout = splitLayout();
    // What App hands over: the saved session, whose pane trees live on each tab.
    const persisted = (workspaceId: string, kind?: string) => ({
      ...serializeWorkspaceState(workspaceId, "/repo", {
        workspaceId, worktrees: [], activeWorktreePath: null, layout,
        sessions: { s1: session("s1", "b1"), s2: session("s2", "b2") },

      }).workspaces[workspaceId],
      target: kind ? { kind } : undefined,
    });
    const published = await publishPersistedLayouts(
      [persisted("idle"), persisted("newer"), persisted("active"), persisted("paired", "pairedDaemon")],
      transportFor,
      "active",
    );
    expect(published).toEqual(["idle"]);
    expect(puts).toHaveLength(1);
    expect(puts[0].baseRevision).toBe(0);
    // Two panes survive with their backend sessions.
    expect(JSON.stringify(puts[0].tabs)).toContain("b1");
    expect(JSON.stringify(puts[0].tabs)).toContain("b2");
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
            if (polls.length === 2) return second.promise;
            return emptyDoc(4);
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
  it("derives the same bucket for the desktop and a paired client of one managed worktree", () => {
    // The paired client sees the host's worktree through its identity, never through a path.
    const desktop = worktree("/Users/alice/repo/.ferryx-worktrees/ws/feat-1", { wsId: "ws", slug: "feat-1" });
    const paired = worktree("C:\\Users\\alice\\repo\\.ferryx-worktrees\\ws\\feat-1", { wsId: "ws", slug: "feat-1" });
    expect(wireWorktreeKey(desktop, "/Users/alice/repo")).toBe("wt:feat-1");
    expect(wireWorktreeKey(paired, "/Users/alice/repo")).toBe("wt:feat-1");
  });

  it("names the main checkout `main` and never a path", () => {
    expect(wireWorktreeKey(worktree("/Users/alice/repo"), "/Users/alice/repo/")).toBe("main");
    expect(wireWorktreeKey(worktree("."), "/Users/alice/repo")).toBe("main");
  });

  it("digests an unmanaged external worktree into 16 hex characters", () => {
    const external = wireWorktreeKey(worktree("/Volumes/scratch/feature-b"), "/Users/alice/repo");
    expect(external).toMatch(/^ext:[0-9a-f]{16}$/);
    // Deterministic and path-free: the same checkout always lands in the same bucket.
    expect(wireWorktreeKey(worktree("/Volumes/scratch/feature-b"), "/Users/alice/repo")).toBe(external);
    expect(external).not.toContain("scratch");
    expect(external).not.toContain("feature-b");
    expect(isValidSharedWorktreeKey(external ?? "")).toBe(true);
    // A different checkout cannot collide by accident with a managed slug.
    expect(wireWorktreeKey(worktree("/Volumes/scratch/feature-c"), "/Users/alice/repo")).not.toBe(external);
  });

  it("refuses a slug the host would reject instead of leaking its path", () => {
    const unsafe = worktree("/Users/alice/repo/.ferryx-worktrees/ws/../escape", { wsId: "ws", slug: "../escape" });
    const key = wireWorktreeKey(unsafe, "/Users/alice/repo");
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
      saved.resolve();
      saved = deferred<void>();
      return { layout: stored, conflict: false };
    },
  });
  const running = new Set(["a", "b", "c", "near", "offline", "mine", "other"]);
  return { transport, stored: () => stored, running };
}

const pane = (id: string): SharedPane => ({ type: "leaf", leafId: `leaf-${id}`, backendSessionId: id });
const paneTab = (id: string, tree: SharedPane = pane(id)): SharedTab =>
  ({ id: `tab-${id}`, kind: "terminal", label: id, pinned: false, paneTree: tree });
const split = (first: SharedPane, second: SharedPane): SharedPane =>
  ({ type: "split", direction: "vertical", ratio: 0.5, first, second });
const row = (sessionId: string, running = true) => ({ sessionId, running, held: false, inWorktree: true });
const ids = (doc: SharedLayout) => doc.tabs.flatMap((tab) => {
  const walk = (node: SharedPane): string[] =>
    node.type === "leaf" ? [node.backendSessionId] : [...walk(node.first), ...walk(node.second)];
  return tab.paneTree ? walk(tab.paneTree) : [tab.id];
}).sort();

/** One window on the owner: what it shows follows what is applied to it. */
function windowOn(owner: ReturnType<typeof ownerMock>, initial: SharedTab[] = [], offline?: () => string | null) {
  const shown = { tabs: initial };
  const loop = createLayoutSyncLoop({
    isPaired: true,
    transport: owner.transport(offline),
    liveSessions: async () => new Set(owner.running),
    firstDocument: async (tabs) => firstSharedTabs(tabs, [...owner.running].map((id) => row(id))),
    readLocal: () => shown.tabs,
    applyRemote: (doc) => { shown.tabs = doc.tabs; },
  });
  return { loop, shown, edit: (tabs: SharedTab[]) => { shown.tabs = tabs; loop.localChanged(); } };
}

describe("layouts that converge", () => {
  beforeEach(() => { vi.useFakeTimers(); });
  afterEach(() => { vi.useRealTimers(); });
  const settle = () => vi.advanceTimersByTimeAsync(3_000);

  it("takes a paired client's first document and shows it to a third machine", async () => {
    const owner = ownerMock();
    let local = [paneTab("mine"), paneTab("gone")];
    const applied: SharedLayout[] = [];
    const loop = createLayoutSyncLoop({
      isPaired: true,
      transport: owner.transport(),
      firstDocument: async (tabs) => firstSharedTabs(tabs, [row("mine"), row("other"), row("gone", false)]),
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

  it("writes no first document while a pane is still starting or nothing runs", () => {
    expect(firstSharedTabs([paneTab("a", pane(""))], [row("b")])).toBeNull();
    expect(firstSharedTabs([paneTab("a")], [row("a", false)])).toEqual([]);
  });

  it("leaves out a pane another machine closed after its put answer was lost", () => {
    const base = [paneTab("a")];
    const mine = [paneTab("a"), paneTab("closed"), paneTab("fresh")];
    const merged = mergeSharedTabs(base, mine, base, new Set(["a", "fresh"]));
    expect(ids({ ...emptyDoc(3), tabs: merged })).toEqual(["a", "fresh"]);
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
      firstDocument: async (tabs) => firstSharedTabs(tabs, [row("a")]),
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

  it("keeps a pane started while the session list was being read", () => {
    const mine = [paneTab("a"), paneTab("daemon-session:new")];
    const merged = mergeSharedTabs([paneTab("a")], mine, [paneTab("a")], new Set(["a"]));
    expect(ids({ ...emptyDoc(2), tabs: merged })).toEqual(["a", "daemon-session:new"]);
  });

  it("places relative and managed-worktree directories", () => {
    const listed = (sessionId: string, cwd: string) =>
      ({ target: { sessionId }, cwd, worktree: null, running: true, providerSession: null });
    const rows = [listed("dot", "."), listed("lane", "/repo/.ferryx-worktrees/ws/x/src"), listed("old", ".orca-worktrees/wt-x")] as unknown as
      Parameters<typeof ownerLayoutSessions>[0];
    expect(ownerLayoutSessions(rows, "main", "/repo").map((item) => item.inWorktree)).toEqual([true, false, false]);
    expect(ownerLayoutSessions(rows, "wt:x", "/repo").map((item) => item.inWorktree)).toEqual([false, true, true]);
  });

  it("does not wait for a pane that died without an owner id", () => {
    const tabs = [paneTab("a"), paneTab("refused", pane(""))];
    expect(firstSharedTabs(tabs, [row("a")])).toBeNull();
    expect(firstSharedTabs(tabs, [row("a")], new Set(["leaf-"]))?.map((tab) => tab.id)).toEqual(["tab-a"]);
  });

  it.each(["poll", "conflict"])("keeps both panes of two windows starting from revision 0 (%s)", async (path) => {
    const owner = ownerMock();
    const one = windowOn(owner);
    const transport = owner.transport();
    let reads = 0;
    const shown = { tabs: [] as SharedTab[] };
    const two = createLayoutSyncLoop({
      isPaired: true,
      // On the conflict path the second window never hears of the first put by reading.
      transport: path === "poll" ? transport : {
        get: (after) => (++reads === 1 ? transport.get(after) : new Promise<SharedLayout>(() => {})),
        put: transport.put,
      },
      firstDocument: async (tabs) => tabs,
      liveSessions: async () => new Set(owner.running),
      readLocal: () => shown.tabs,
      applyRemote: (doc) => { shown.tabs = doc.tabs; },
    });
    void one.loop.start();
    void two.start();
    await settle();
    one.edit([paneTab("a")]);
    await vi.advanceTimersByTimeAsync(200);
    shown.tabs = [paneTab("b")];
    two.localChanged();
    await settle();
    await settle();

    expect(ids(owner.stored())).toEqual(["a", "b"]);
    one.loop.stop();
    two.stop();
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
      liveSessions: async () => {
        shown.tabs = [...shown.tabs, paneTab("late")];
        return new Set(["a", "b", "near"]);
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

  it("waits for a proxy pane's owner id instead of splitting its tab up", () => {
    const tabs = [paneTab("a", split(pane("a"), pane("daemon-session:b")))];
    expect(firstSharedTabs(tabs, [row("a"), row("b")])).toBeNull();
  });

  it("asks again while the first document is unknown, and writes it without an edit", async () => {
    const owner = ownerMock();
    let asked = 0;
    const loop = createLayoutSyncLoop({
      isPaired: true,
      transport: owner.transport(),
      firstDocument: async (tabs) => (++asked < 3 ? null : tabs),
      readLocal: () => [paneTab("a")],
      applyRemote: () => {},
    });
    void loop.start();
    await vi.advanceTimersByTimeAsync(10_000);
    expect(ids(owner.stored())).toEqual(["a"]);
    expect(asked).toBe(3);
    loop.stop();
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
