import { fakeApp, manualClock, settle } from "../../../connection/testing/fakes";
import type { LiveConnection } from "../../../connection/types";
import { createChatHistory, OLDER_TURNS } from "./history";
import { answer, refusal } from "../../worktrees/testing";
import { answered, chatWorld, said, words } from "./testing";

jest.mock("../../worktrees/screenTesting", () => ({}));
jest.mock("../../testing/phone", () => ({}));

function open(turns: readonly object[], more: Parameters<typeof chatWorld>[1] = {}, agentType = "claude") {
  const chat = chatWorld(turns, more);
  const [clock, app] = [manualClock(), fakeApp()];
  const listeners = new Set<() => void>();
  let connected = true;
  const connection = {
    fetch: async (path: string) => {
      if (path === "/api/v1/sessions") return { status: 200, headers: {}, body: new TextEncoder().encode(JSON.stringify({ sessions: [{ sessionId: "one", providerSession: { id: "p1" } }] })) };
      return (await chat.routes[`GET ${path}`]!()) ?? { status: 404, headers: {}, body: new TextEncoder().encode('{"code":"NOT_FOUND"}') };
    },
  } as unknown as LiveConnection;
  const history = createChatHistory({
    link: { connection: () => (connected ? connection : null), subscribe: (listener) => (listeners.add(listener), () => listeners.delete(listener)) },
    clock, app: app.port, session: { sessionId: "one", agentType },
  });
  return {
    ...chat, history, clock, app,
    ids: () => history.state().entries.map(({ id }) => id),
    async poll() {
      chat.next();
      clock.advance(3_000);
      await settle();
    },
    connect(next: boolean) {
      connected = next;
      for (const listener of listeners) listener();
    },
  };
}

it("reads the newest page and keeps turns that did not change", async () => {
  const { history, poll, world } = open([said("u1", "hi"), answered("a1", [words("one")])]);
  await settle();
  const [user, before] = history.state().entries;
  world.turns = [said("u1", "hi"), answered("a1", [words("one two")])];
  await poll();
  expect(history.state().entries[0]).toBe(user);
  expect(history.state().entries[1]).not.toBe(before);
  history.dispose();
});

it("older pages come before the newest, once each, until the beginning", async () => {
  const { history, ids } = open([said("u3", "c")], { page: { hasMore: true }, older: { 100: { turns: [said("u1", "a"), said("u2", "b"), said("u3", "c")], cursor: { streamId: "s", offset: 0 }, hasMore: false } } });
  await settle();
  expect(history.state().older).toBe("more");
  await history.loadOlder();
  expect(ids()).toEqual(["u1", "u2", "u3"]);
  expect(history.state()).toMatchObject({ older: "none", loadedOlder: true });
  history.dispose();
});

it("an older page that fails says so and can be asked for again", async () => {
  const { history, world, ids } = open([said("u2", "b")], { page: { hasMore: true } });
  await settle();
  world.refuse = "HOST_BUSY";
  await history.loadOlder();
  expect(history.state()).toMatchObject({ older: "more", problem: "older" });
  world.refuse = null;
  world.older = { 100: { turns: [said("u1", "a")], cursor: null } };
  await history.loadOlder();
  expect(ids()).toEqual(["u1", "u2"]);
  history.dispose();
});

it("turns that leave the newest page stay above it when older pages were read", async () => {
  const { history, world, poll, ids } = open([said("u2", "b"), said("u3", "c")], { page: { hasMore: true }, older: { 100: { turns: [said("u1", "a")], cursor: null } } });
  await settle();
  await history.loadOlder();
  world.turns = [said("u3", "c"), said("u4", "d")];
  world.page = { hasMore: true, cursor: { streamId: "s", offset: 200 } };
  await poll();
  expect(ids()).toEqual(["u1", "u2", "u3", "u4"]);
  history.dispose();
});

it("a very long way back lets the newest go and returns to them", async () => {
  const many = Array.from({ length: OLDER_TURNS + 50 }, (_, index) => said(`o${index}`, "x"));
  const { history, ids } = open([said("new", "n")], { page: { hasMore: true }, older: { 100: { turns: many, cursor: null } } });
  await settle();
  await history.loadOlder();
  expect(history.state().cut).toBe(true);
  expect(ids()).toHaveLength(OLDER_TURNS);
  history.showNewest();
  expect(ids()).toEqual(["new"]);
  history.dispose();
});

it("a message on its way goes once the agent's record shows it, and not for an older one that says the same", async () => {
  const { history, world, poll } = open([said("u1", "again")]);
  await settle();
  history.showOutgoing({ id: "m1", text: "again", at: 0 });
  await poll();
  expect(history.state().entries.map(({ pending }) => pending === true)).toEqual([false, true]);
  world.turns = [said("u1", "again"), said("u2", "again")];
  await poll();
  expect(history.state().entries.map(({ id }) => id)).toEqual(["u1", "u2"]);
  history.showOutgoing({ id: "m2", text: "no", at: 0 });
  history.withdrawOutgoing("m2");
  expect(history.state().entries).toHaveLength(2);
  history.dispose();
});

it("what was kept on the phone is replaced by the computer's answer and never the other way", async () => {
  const { history, ids, connect, poll } = open([said("u1", "new")]);
  const page = { source: "claude-transcript", availability: "native", turns: [said("old", "kept")], hasMore: false, generation: "0" } as never;
  history.restore(page);
  expect(history.state()).toMatchObject({ stored: true, phase: "shown" });
  await settle();
  await poll();
  expect(ids()).toEqual(["u1"]);
  history.restore(page);
  connect(false);
  expect(ids()).toEqual(["u1"]);
  history.dispose();
});

it("a failed read keeps what was read last", async () => {
  const { history, world, poll, ids } = open([said("u1", "hi")]);
  await settle();
  world.refuse = "HOST_BUSY";
  await poll();
  expect(history.state().problem).toBe("refresh");
  expect(ids()).toEqual(["u1"]);
  world.refuse = null;
  await poll();
  expect(history.state().problem).toBeNull();
  history.dispose();
});

it("nothing is asked for while the app is not seen", async () => {
  const { history, app, clock, of } = open([said("u1", "hi")]);
  await settle();
  app.show(false);
  const before = of("/history").length;
  clock.advance(9_000);
  await settle();
  expect(of("/history")).toHaveLength(before);
  app.show(true);
  await settle();
  expect(of("/history").length).toBeGreaterThan(before);
  history.dispose();
});

it("a computer without an owner gives the older kind of history", async () => {
  const { history } = open([], {
    capabilities: { referenceOwnerId: undefined },
    routes: { "/api/v1/agent-history/one": () => ({ status: 200, headers: {}, body: new TextEncoder().encode(JSON.stringify({ items: [{ ordinal: 1, role: "user", text: "hello" }, { ordinal: 2, role: "assistant", text: "hi there" }], sessionId: "one", nextCursor: null, partial: false, warnings: [] })) }) },
  });
  await settle();
  await settle();
  expect(history.state().entries.map(({ role }) => role)).toEqual(["user", "assistant"]);
  history.dispose();
});

it("a session without an agent has no chat", async () => {
  const { history, asked } = open([], {}, "");
  await settle();
  expect(history.state().problem).toBe("noAgent");
  expect(asked).toHaveLength(0);
  history.dispose();
});

/** Answers that come when the test says so. */
function held() {
  const waiting: ((value: ReturnType<typeof answer>) => void)[] = [];
  return { route: () => new Promise<ReturnType<typeof answer>>((resolve) => void waiting.push(resolve)), give: (value: ReturnType<typeof answer>) => waiting.shift()!(value) };
}
const HISTORY = "/api/v1/reference-chat/one/history";

it("a refusal for a daemon that is gone does not touch the chat of the one that runs now", async () => {
  const { history, world, connect, clock, next, ids } = open([said("u1", "hi")]);
  await settle();
  const late = held();
  world.routes = { [HISTORY]: late.route };
  next();
  clock.advance(3_000);
  await settle();
  world.routes = {};
  world.capabilities = { daemonEpoch: "8" };
  connect(false);
  connect(true);
  await settle();
  late.give(refusal("NOT_FOUND", 404));
  await settle();
  expect(ids()).toEqual(["u1"]);
  expect(history.state().problem).toBeNull();
  history.dispose();
});

it("an older page that comes too late does not promise more", async () => {
  const { history, world, poll } = open([said("u2", "b")], { page: { hasMore: true } });
  await settle();
  const late = held();
  world.routes = { [HISTORY]: late.route };
  const loading = history.loadOlder();
  await settle();
  world.routes = {};
  world.page = { hasMore: false, cursor: { streamId: "s", offset: 0 } };
  await poll();
  expect(history.state().older).toBe("none");
  late.give(answer({ source: "claude-transcript", availability: "native", turns: [said("u1", "a")], hasMore: true, generation: "1", cursor: { streamId: "s", offset: 50 } }));
  await loading;
  expect(history.state().older).toBe("none");
  history.dispose();
});

it("earlier messages of the older kind of history also come while the newest are read", async () => {
  const late = held();
  const items = (ordinal: number, text: string, nextCursor: number | null) => answer({ items: [{ ordinal, role: "user", text }], sessionId: "one", nextCursor, partial: false, warnings: [] });
  const { history, world, clock } = open([], { capabilities: { referenceOwnerId: undefined }, routes: { "/api/v1/agent-history/one": () => items(5, "late", 5) } });
  await settle();
  await settle();
  expect(history.state().older).toBe("more");
  world.routes = { "/api/v1/agent-history/one": late.route };
  clock.advance(3_000);
  await settle();
  const loading = history.loadOlder();
  late.give(items(5, "late", 5));
  await settle();
  late.give(items(1, "early", null));
  await loading;
  expect(history.state().entries).toHaveLength(2);
  expect(history.state().older).toBe("none");
  history.dispose();
});

it("an event that is not whole is no event", async () => {
  const { history } = open([said("u1", "hi")]);
  await settle();
  expect(() => history.onFrame('{"type":"referenceHistoryChanged"')).not.toThrow();
  history.dispose();
});
