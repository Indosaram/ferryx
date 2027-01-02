import { AppState, type AppStateStatus } from "react-native";

import type { ChatTexts, PhoneData } from "../../../../modules/ferryx-migration";
import { manualClock } from "../../../connection/testing/fakes";
import { storesOf } from "./stores";

afterEach(() => jest.restoreAllMocks());

function fakeData() {
  const kept = new Map<string, string>();
  const set = jest.fn(async (changes: Record<string, string | null>) => {
    for (const [key, value] of Object.entries(changes)) {
      if (value === null) kept.delete(key);
      else kept.set(key, value);
    }
  });
  const chatTexts: ChatTexts = {
    get: (key) => kept.get(key) ?? null,
    keys: (prefix) => [...kept.keys()].filter((key) => key.startsWith(prefix)),
    set,
  };
  const data = {
    chatTexts,
    session: () => null,
    sessionExpired: () => false,
    subscribe: () => () => undefined,
  } as unknown as PhoneData;
  return { data, set };
}

it("registers a single AppState listener across PhoneData instances and flushes each", () => {
  const heard: ((state: AppStateStatus) => void)[] = [];
  const spy = jest.spyOn(AppState, "addEventListener").mockImplementation((_type, listener) => {
    heard.push(listener);
    return { remove: jest.fn() };
  });

  const first = fakeData();
  const second = fakeData();
  const a = storesOf(first.data, manualClock());
  const b = storesOf(second.data, manualClock());

  expect(spy).toHaveBeenCalledTimes(1);

  a.texts.storage.setItem("k1", "v1");
  b.texts.storage.setItem("k2", "v2");
  for (const listener of heard) listener("background");

  expect(first.set).toHaveBeenCalledWith({ k1: "v1" });
  expect(second.set).toHaveBeenCalledWith({ k2: "v2" });
});
