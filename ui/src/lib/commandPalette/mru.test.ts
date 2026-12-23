import { beforeEach, describe, expect, it, vi } from "vitest";

import { COMMAND_PALETTE_MRU_STORAGE_KEY } from "../storageKeys";
import {
  clearPaletteMru,
  loadPaletteMru,
  MAX_PALETTE_MRU_ENTRIES,
  recordPaletteMru,
  subscribePaletteMru,
} from "./mru";

describe("commandPalette MRU store", () => {
  beforeEach(() => {
    window.localStorage.clear();
    clearPaletteMru();
  });

  it("records, deduplicates, moves recent keys to the front, and caps length", () => {
    recordPaletteMru("wt:p1:/a");
    recordPaletteMru("wt:p1:/b");
    recordPaletteMru("wt:p1:/a");
    expect(loadPaletteMru()).toEqual(["wt:p1:/a", "wt:p1:/b"]);

    for (let i = 0; i < MAX_PALETTE_MRU_ENTRIES + 5; i += 1) {
      recordPaletteMru(`item:${i}`);
    }
    const stored = loadPaletteMru();
    expect(stored).toHaveLength(MAX_PALETTE_MRU_ENTRIES);
    expect(stored[0]).toBe(`item:${MAX_PALETTE_MRU_ENTRIES + 4}`);
  });

  it("recovers safely from malformed storage data", () => {
    window.localStorage.setItem(COMMAND_PALETTE_MRU_STORAGE_KEY, "{invalid json");
    expect(loadPaletteMru()).toEqual([]);

    window.localStorage.setItem(COMMAND_PALETTE_MRU_STORAGE_KEY, JSON.stringify(["ok", 123, "", "ok", "second"]));
    expect(loadPaletteMru()).toEqual(["ok", "second"]);
  });

  it("notifies subscribers on record and clear", () => {
    const listener = vi.fn();
    const unsub = subscribePaletteMru(listener);
    recordPaletteMru("browser:b1");
    expect(listener).toHaveBeenCalledTimes(1);
    clearPaletteMru();
    expect(listener).toHaveBeenCalledTimes(2);
    expect(loadPaletteMru()).toEqual([]);
    unsub();
  });

  it("returns a referentially stable empty snapshot when storage is absent or throws", () => {
    const a = loadPaletteMru(null);
    const b = loadPaletteMru(null);
    expect(Object.is(a, b)).toBe(true);

    const throwingStorage = {
      getItem: () => {
        throw new Error("SecurityError");
      },
    } as unknown as Storage;
    const c = loadPaletteMru(throwingStorage);
    expect(Object.is(a, c)).toBe(true);
  });
});
