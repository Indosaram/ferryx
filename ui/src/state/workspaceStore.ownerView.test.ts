import { afterEach, describe, expect, it } from "vitest";

import { createFakeViewOwner, whenViews } from "../test/fakeViewOwner";
import { createWorkspaceViewStore, type WorkspaceViewStore } from "./workspaceViewSync";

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

    await first.reorder("ws", ["wt:a", "main"]);
    await whenViews(second, () => orderOf(second)?.[0] === "wt:a");
    await second.markRead("ws", "leaf");
    await whenViews(first, () => markOf(first)?.readAt !== undefined);

    expect(orderOf(first)).toEqual(["wt:a", "main"]);
    expect(owner.view.worktreeOrder).toEqual(["wt:a", "main"]);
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

  it("writes no order while a hub owns it", async () => {
    const owner = createFakeViewOwner("ws", { worktreeOrder: undefined });
    const store = client();
    store.follow([owner.owner]);
    await whenViews(store, () => store.getSnapshot().views.ws !== undefined);

    await store.reorder("ws", ["main"]);
    await store.importOrder("ws", ["main"]);

    expect(owner.writes).toEqual([]);
    expect(store.getSnapshot().orders).toEqual({});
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

    const write = store.reorder("ws", ["wt:a", "main"]);
    await whenViews(store, () => store.getSnapshot().views.ws?.revision === 1);
    owner.change({ worktreeOrder: ["main", "wt:b"] });
    await whenViews(store, () => store.getSnapshot().views.ws?.revision === owner.view.revision);
    release();
    await write;

    expect(store.getSnapshot().views.ws?.worktreeOrder).toEqual(["main", "wt:b"]);
  });
});
