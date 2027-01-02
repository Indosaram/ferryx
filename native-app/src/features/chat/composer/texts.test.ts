import { deferred, manualClock } from "../../../connection/testing/fakes";
import { createTexts } from "./texts";

beforeEach(() => void jest.spyOn(console, "warn").mockImplementation(() => undefined));
afterEach(() => jest.restoreAllMocks());

/** A store whose writes end when the test says so; as on the phone, a refused one changes nothing. */
function slowStore() {
  const kept = new Map<string, string>();
  const writes: ReturnType<typeof deferred<void>>[] = [];
  const texts = createTexts({
    get: (key) => kept.get(key) ?? null,
    keys: (prefix) => [...kept.keys()].filter((key) => key.startsWith(prefix)),
    async set(changes) {
      const write = deferred<void>();
      writes.push(write);
      await write.promise;
      for (const [key, value] of Object.entries(changes)) {
        if (value === null) kept.delete(key);
        else kept.set(key, value);
      }
    },
  }, manualClock());
  return { kept, writes, texts };
}

it("a text that was refused counts as unsaved until a later write stores it", async () => {
  const { kept, writes, texts } = slowStore();
  const first = texts.together(() => texts.storage.setItem("a", "precious"));
  const second = texts.together(() => texts.storage.setItem("b", "other"));
  expect(writes).toHaveLength(1);
  writes[0]!.reject(new Error("full"));
  await expect(first).rejects.toThrow("full");
  expect(texts.unsaved()).toBe(true);
  expect(texts.storage.getItem("a")).toBe("precious");
  await Promise.resolve();
  expect(writes).toHaveLength(2);
  writes[1]!.resolve();
  await second;
  expect(texts.unsaved()).toBe(false);
  expect([...kept]).toEqual([["b", "other"], ["a", "precious"]]);
});

it("writes to the same key run in order so an older write cannot overwrite a newer one", async () => {
  const { kept, writes, texts } = slowStore();
  const first = texts.together(() => texts.storage.setItem("k", "old"));
  const second = texts.together(() => texts.storage.setItem("k", "new"));
  expect(writes).toHaveLength(1);
  writes[0]!.resolve();
  await first;
  await Promise.resolve();
  expect(writes).toHaveLength(2);
  writes[1]!.resolve();
  await second;
  expect(kept.get("k")).toBe("new");
  expect(texts.storage.getItem("k")).toBe("new");
});

it("a text that was refused after the person signed out is not written again", async () => {
  const { kept, writes, texts } = slowStore();
  const first = texts.together(() => texts.storage.setItem("a", "secret"));
  texts.forget();
  writes[0]!.reject(new Error("full"));
  await expect(first).rejects.toThrow("full");
  expect(texts.unsaved()).toBe(false);
  await texts.together(() => undefined);
  expect(writes).toHaveLength(1);
  expect(kept.size).toBe(0);
});

it("a queued write does not run after sign-out", async () => {
  const { kept, writes, texts } = slowStore();
  const first = texts.together(() => texts.storage.setItem("a", "one"));
  const second = texts.together(() => texts.storage.setItem("b", "two"));
  expect(writes).toHaveLength(1);
  texts.forget();
  writes[0]!.resolve();
  await first;
  await second;
  expect(writes).toHaveLength(1);
  expect(kept.has("b")).toBe(false);
});
