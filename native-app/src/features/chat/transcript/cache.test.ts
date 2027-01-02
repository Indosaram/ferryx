import { manualClock, settle } from "../../../connection/testing/fakes";
import { createChatCache } from "./cache";
import { disk } from "./testing";

jest.mock("../../worktrees/screenTesting", () => ({}));
jest.mock("../../testing/phone", () => ({}));
jest.mock("expo-file-system", () => jest.requireActual("./testing").fakeFiles());
jest.mock("expo-crypto", () => jest.requireActual("./testing").fakeCrypto());

const page = (text: string, count = 1) => ({ source: "claude-transcript", availability: "native", hasMore: false, generation: "1", turns: Array.from({ length: count }, (_, index) => ({ id: `t${index}`, role: "user", parts: [{ kind: "text", text }] })) }) as never;

function keys() {
  let key: string | null = null;
  let session: { token: string } | null = { token: "t" };
  const listeners = new Set<() => void>();
  return {
    session: () => session,
    chatKey: () => key,
    async setChatKey(next: string) {
      key = next;
      for (const listener of listeners) listener();
    },
    subscribe: (listener: () => void) => (listeners.add(listener), () => void listeners.delete(listener)),
    signOut() {
      key = session = null;
      for (const listener of listeners) listener();
    },
  };
}
beforeEach(() => disk.clear());

it("a chat comes back as it was kept, and its file holds none of its words", async () => {
  const phone = keys();
  const cache = createChatCache(phone, manualClock());
  cache.keep("one", { page: page("a secret plan"), seen: "t0" });
  await cache.flush();
  expect(Buffer.concat([...disk.values()]).toString("latin1")).not.toContain("secret");
  expect([...disk.keys()].join()).not.toContain("one");
  await expect(createChatCache(phone, manualClock()).read("one")).resolves.toMatchObject({ seen: "t0", page: { turns: [{ id: "t0" }] } });
});

it("is written once for many changes", async () => {
  const clock = manualClock();
  const cache = createChatCache(keys(), clock);
  cache.keep("one", { page: page("a"), seen: null });
  cache.keep("one", { page: page("b"), seen: null });
  expect(disk.size).toBe(0);
  clock.advance(4_000);
  await cache.flush();
  await settle();
  await expect(cache.read("one")).resolves.toMatchObject({ page: { turns: [{ parts: [{ text: "b" }] }] } });
});

it("signing out removes every chat and its key", async () => {
  const phone = keys();
  const cache = createChatCache(phone, manualClock());
  cache.keep("one", { page: page("a"), seen: null });
  await cache.flush();
  expect(disk.size).toBe(1);
  cache.keep("one", { page: page("b"), seen: null });
  phone.signOut();
  await cache.flush();
  expect(disk.size).toBe(0);
  await expect(cache.read("one")).resolves.toBeNull();
});

it("a damaged file is no chat and goes", async () => {
  const phone = keys();
  const cache = createChatCache(phone, manualClock());
  cache.keep("one", { page: page("a"), seen: null });
  await cache.flush();
  const [name] = disk.keys();
  disk.set(name!, disk.get(name!)!.map((byte) => byte ^ 1));
  await expect(cache.read("one")).resolves.toBeNull();
  expect(disk.size).toBe(0);
});

it("keeps 60 chats and the end of a long one", async () => {
  const cache = createChatCache(keys(), manualClock());
  for (let index = 0; index < 62; index += 1) {
    cache.keep(`chat ${index}`, { page: page("x"), seen: null });
    await cache.flush();
  }
  expect(disk.size).toBe(60);
  await expect(cache.read("chat 0")).resolves.toBeNull();
  cache.keep("long", { page: page("y".repeat(400_000), 6), seen: null });
  await cache.flush();
  expect((await cache.read("long"))!.page.turns.map(({ id }) => id)).toEqual(["t3", "t4", "t5"]);
});

it("nothing of an account is written once it signed out, also by what was under way", async () => {
  const phone = keys();
  const cache = createChatCache(phone, manualClock());
  cache.keep("one", { page: page("a"), seen: null });
  const first = cache.flush();
  phone.signOut();
  await first;
  expect(phone.chatKey()).toBeNull();
  expect(disk.size).toBe(0);
});

it("chats that are kept together for the first time are all readable", async () => {
  const phone = keys();
  const cache = createChatCache(phone, manualClock());
  cache.keep("one", { page: page("a"), seen: "t0" });
  cache.keep("two", { page: page("b"), seen: "t0" });
  await cache.flush();
  for (const name of ["one", "two"]) await expect(cache.read(name)).resolves.toMatchObject({ seen: "t0" });
});
