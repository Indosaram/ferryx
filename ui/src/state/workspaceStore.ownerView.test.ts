import { afterEach, describe, expect, it, vi } from "vitest";

import { createFakeViewOwner, whenViews } from "../test/fakeViewOwner";
import { createWorkspaceViewStore, type WorkspaceViewStore, type WorkspaceViewTransport } from "./workspaceViewSync";

const stores: WorkspaceViewStore[] = [];
function client() {
  const store = createWorkspaceViewStore();
  stores.push(store);
  return store;
}
const orderOf = (store: WorkspaceViewStore) => store.getSnapshot().views.ws?.worktreeOrder;
const markOf = (store: WorkspaceViewStore) => store.getSnapshot().views.ws?.marks[0];

afterEach(() => {
  for (const store of stores.splice(0)) store.follow([]);
});

describe("owner workspace view", () => {
  it("converges two clients after a reorder and a read", async () => {
    const owner = createFakeViewOwner("ws", {
      worktreeOrder: ["main", "wt:a"],
      marks: [{ leafId: "leaf", state: "unread", episodeId: "done:1" }],
    });
    const first = client();
    const second = client();
    first.follow([owner.owner]);
    second.follow([owner.owner]);
    await Promise.all([first, second].map((store) => whenViews(store, () => orderOf(store) !== undefined)));

    await first.reorder("ws", ["wt:a", "main"], ["main", "wt:a"]);
    await whenViews(second, () => orderOf(second)?.[0] === "wt:a");
    await second.markRead("ws", "leaf");
    await whenViews(first, () => markOf(first)?.readAt !== undefined);

    expect(orderOf(first)).toEqual(["wt:a", "main"]);
    expect(owner.view.worktreeOrder).toEqual(["wt:a", "main"]);
  });

  it.each([
    ["sends a drag once when the owner's order is unchanged", ["main", "wt:a", "wt:b"], ["wt:b", "main", "wt:a"], 1],
    ["sends a drag when only rows one side does not know differ", ["wt:new", "main", "wt:b"], ["wt:b", "main", "wt:a"], 1],
    ["keeps an order changed on another desktop meanwhile", ["wt:a", "main", "wt:b"], ["wt:a", "main", "wt:b"], 0],
    ["gives the dragged order to an owner without one", [], ["wt:b", "main", "wt:a"], 1],
  ])("before the owner's first answer: %s", async (_, stored, expected, writes) => {
    const owner = createFakeViewOwner("ws", { worktreeOrder: stored });
    const inner = owner.owner.connect();
    let answer!: () => void;
    const reachable = new Promise<void>((resolve) => { answer = resolve; });
    const store = client();
    store.follow([{ ...owner.owner, connect: () => ({
      read: async (afterRevision) => { await reachable; return inner.read(afterRevision); },
      write: inner.write,
    }) }]);

    // Two drags: only the last order counts, compared with what was shown before the first.
    const first = store.reorder("ws", ["wt:a", "main", "wt:b"], ["main", "wt:a", "wt:b"]);
    const last = store.reorder("ws", ["wt:b", "main", "wt:a"], ["wt:a", "main", "wt:b"]);
    answer();
    await Promise.all([first, last]);

    expect(owner.writes).toHaveLength(writes);
    expect(owner.view.worktreeOrder).toEqual(expected);
    expect(orderOf(store)).toEqual(expected);
  });

  it("drops an order it could not send once another desktop ordered the rows", async () => {
    const owner = createFakeViewOwner("ws", { worktreeOrder: ["main", "wt:a", "wt:b"] });
    const inner = owner.owner.connect();
    const store = client();
    store.follow([{ ...owner.owner, connect: () => ({
      read: inner.read,
      write: async () => { throw new Error("offline"); },
    }) }]);
    await whenViews(store, () => orderOf(store) !== undefined);

    // Neither drag reached the owner, so both start from the order the owner still has.
    await store.reorder("ws", ["wt:a", "main", "wt:b"], ["main", "wt:a", "wt:b"]);
    await store.reorder("ws", ["wt:b", "wt:a", "main"], ["wt:a", "main", "wt:b"]);
    expect(orderOf(store)).toEqual(["wt:b", "wt:a", "main"]);
    expect(store.getSnapshot().unsentOrder).toBe(true);

    owner.change({ worktreeOrder: ["main", "wt:b", "wt:a"] });
    await whenViews(store, () => !store.getSnapshot().unsentOrder && orderOf(store)?.[0] === "main");
    expect(orderOf(store)).toEqual(["main", "wt:b", "wt:a"]);
    expect(owner.writes).toEqual([]);
  });

  it("sends an offline drag from an order this desktop's pins changed", async () => {
    const owner = createFakeViewOwner("ws", { worktreeOrder: ["wt:a", "wt:b", "wt:c"] });
    const inner = owner.owner.connect();
    let offline = true;
    const store = client();
    store.follow([{ ...owner.owner, connect: () => ({
      read: inner.read,
      write: async (base, change) => {
        if (offline) throw new Error("offline");
        return inner.write(base, change);
      },
    }) }]);
    await whenViews(store, () => orderOf(store) !== undefined);

    // "wt:c" is pinned here, so it is shown first.
    await store.reorder("ws", ["wt:c", "wt:b", "wt:a"], ["wt:c", "wt:a", "wt:b"]);
    offline = false;
    owner.change({ marks: [] });
    await whenViews(store, () => !store.getSnapshot().unsentOrder && owner.writes.length === 1);

    expect(owner.view.worktreeOrder).toEqual(["wt:c", "wt:b", "wt:a"]);
  });

  it("sends a second drag made after the first one's answer was lost", async () => {
    const owner = createFakeViewOwner("ws", { worktreeOrder: ["main", "wt:a", "wt:b"] });
    const inner = owner.owner.connect();
    let answer!: () => void;
    const held = new Promise<void>((resolve) => { answer = resolve; });
    let lost = false;
    const store = client();
    store.follow([{ ...owner.owner, connect: () => ({
      read: async (after) => {
        const view = await inner.read(after);
        if (view && view.revision > 0) await held;
        return view;
      },
      write: async (base, change) => {
        const result = await inner.write(base, change);
        if (lost) return result;
        lost = true;
        throw new Error("answer lost");
      },
    }) }]);
    await whenViews(store, () => orderOf(store) !== undefined);

    await store.reorder("ws", ["wt:a", "main", "wt:b"], ["main", "wt:a", "wt:b"]);
    const second = store.reorder("ws", ["wt:b", "wt:a", "main"], ["wt:a", "main", "wt:b"]);
    answer();
    await second;
    await whenViews(store, () => !store.getSnapshot().unsentOrder);

    expect(owner.view.worktreeOrder).toEqual(["wt:b", "wt:a", "main"]);
    expect(orderOf(store)).toEqual(["wt:b", "wt:a", "main"]);
  });

  it("imports a local order once, whenever the stored order is empty", async () => {
    const owner = createFakeViewOwner("ws", {
      revision: 4,
      marks: [{ leafId: "leaf", state: "unread", episodeId: "done:1" }],
    });
    const first = client();
    const second = client();
    first.follow([owner.owner]);
    second.follow([owner.owner]);
    await Promise.all([first, second].map((store) => whenViews(store, () => orderOf(store) !== undefined)));

    await first.importOrder("ws", ["wt:a", "main"]);
    // The second client's base is stale or already filled; either way it must not overwrite.
    await second.importOrder("ws", ["main", "wt:a"]);

    expect(owner.view.worktreeOrder).toEqual(["wt:a", "main"]);
    expect(owner.writes).toHaveLength(1);
  });

  it("does not clear a newer episode with a read of the older one", async () => {
    const owner = createFakeViewOwner("ws", { marks: [{ leafId: "leaf", state: "unread", episodeId: "done:1" }] });
    const store = client();
    store.follow([owner.owner]);
    await whenViews(store, () => markOf(store) !== undefined);

    // The owner moves on before the read of episode 1 lands, so the write conflicts.
    owner.change({ marks: [{ leafId: "leaf", state: "unread", episodeId: "done:2" }] });
    await store.markRead("ws", "leaf");

    expect(owner.view.marks).toEqual([{ leafId: "leaf", state: "unread", episodeId: "done:2" }]);
    expect(owner.writes).toEqual([]);
  });

  describe("when the owner's document was unknown for a while", () => {
    const unavailable = { code: "MACHINE_SERVICE_UNAVAILABLE", message: "" };
    /** A store whose reads and writes fail until `reach` names the document that answers. */
    const switchable = (first: WorkspaceViewTransport | null) => {
      let answering = first;
      let fail: ((error: unknown) => void) | undefined;
      const transport: WorkspaceViewTransport = {
        read: (after) => new Promise((resolve, reject) => {
          if (!answering) return reject(unavailable);
          fail = reject;
          answering.read(after).then(resolve, reject);
        }),
        write: async (base, change) => {
          if (!answering) throw unavailable;
          return answering.write(base, change);
        },
      };
      return {
        transport,
        lose: () => { answering = null; fail?.(unavailable); },
        reach: (next: WorkspaceViewTransport) => { answering = next; },
      };
    };

    afterEach(() => {
      vi.useRealTimers();
      vi.restoreAllMocks();
    });

    it("reads another document that has the same revision, and writes onto it", async () => {
      vi.useFakeTimers();
      vi.spyOn(console, "warn").mockImplementation(() => {});
      const old = createFakeViewOwner("ws", { revision: 3, worktreeOrder: ["main", "wt:a"] });
      const owner = createFakeViewOwner("ws", { revision: 3, worktreeOrder: ["wt:a", "main"] });
      const link = switchable(old.owner.connect());
      const store = client();
      store.follow([{ ...owner.owner, connect: () => link.transport }]);
      await whenViews(store, () => orderOf(store)?.[0] === "main");

      link.lose();
      await vi.advanceTimersByTimeAsync(0);
      link.reach(owner.owner.connect());
      // Dragged before the next read: it was made from an order the owner does not have.
      await store.reorder("ws", ["main", "wt:a"], ["main", "wt:a"]);

      expect(owner.writes).toEqual([]);
      expect(orderOf(store)).toEqual(["wt:a", "main"]);
    });

    it("applies a drag made before the first answer once the owner is reached", async () => {
      vi.useFakeTimers();
      vi.spyOn(console, "warn").mockImplementation(() => {});
      const owner = createFakeViewOwner("ws", { revision: 3, worktreeOrder: ["main", "wt:a"] });
      const link = switchable(null);
      const store = client();
      store.follow([{ ...owner.owner, connect: () => link.transport }]);
      await vi.advanceTimersByTimeAsync(0);

      const dragged = store.reorder("ws", ["wt:a", "main"], ["main", "wt:a"]);
      expect(store.getSnapshot().orders.ws).toEqual(["wt:a", "main"]);
      expect(store.getSnapshot().unsentOrder).toBe(true);
      link.reach(owner.owner.connect());
      await vi.advanceTimersByTimeAsync(1_000);
      await dragged;

      expect(owner.view.worktreeOrder).toEqual(["wt:a", "main"]);
      expect(store.getSnapshot().unsentOrder).toBe(false);
    });

    it("applies a read mark whose write did not reach the owner", async () => {
      vi.useFakeTimers();
      vi.spyOn(console, "warn").mockImplementation(() => {});
      const owner = createFakeViewOwner("ws", { marks: [{ leafId: "leaf", state: "unread", episodeId: "done:1" }] });
      const link = switchable(owner.owner.connect());
      const store = client();
      store.follow([{ ...owner.owner, connect: () => link.transport }]);
      await whenViews(store, () => markOf(store) !== undefined);

      link.lose();
      await store.markRead("ws", "leaf");
      expect(owner.writes).toEqual([]);
      link.reach(owner.owner.connect());
      await vi.advanceTimersByTimeAsync(1_000);
      await whenViews(store, () => markOf(store)?.readAt !== undefined);

      expect(owner.view.marks[0]?.readAt).toBe(1);
    });
  });

  it("ignores a late write answer older than the view it already holds", async () => {
    const owner = createFakeViewOwner("ws", { worktreeOrder: ["main"] });
    const inner = owner.owner.connect();
    let release!: () => void;
    const held = new Promise<void>((resolve) => { release = resolve; });
    const store = client();
    store.follow([{ ...owner.owner, connect: () => ({
      read: inner.read,
      write: async (base, change) => {
        const answer = await inner.write(base, change);
        await held;
        return answer;
      },
    }) }]);
    await whenViews(store, () => orderOf(store) !== undefined);

    const write = store.reorder("ws", ["wt:a", "main"], ["main", "wt:a"]);
    await whenViews(store, () => store.getSnapshot().views.ws?.revision === 1);
    owner.change({ worktreeOrder: ["main", "wt:b"] });
    await whenViews(store, () => store.getSnapshot().views.ws?.revision === owner.view.revision);
    release();
    await write;

    expect(store.getSnapshot().views.ws?.worktreeOrder).toEqual(["main", "wt:b"]);
  });
});
